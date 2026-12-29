// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The worker connection's WebSocket: the upgrade, and how the engine frames
//! the JSON envelopes it writes to a worker.
//!
//! axum's `WebSocket` sends every message as one frame and exposes no frame
//! API, so the worker endpoint upgrades to a tokio-tungstenite stream instead
//! and fragments large envelopes itself (see [`json_frames`]). An envelope
//! kept in pieces goes out in the same frames, the pieces it shares borrowed
//! rather than copied (see [`encoded_frames`]). The engine reads the other
//! direction itself, with [`InboundReader`], so that a message over the limit
//! is dropped instead of ending the connection.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    body::Body,
    extract::{
        FromRequestParts,
        ws::rejection::{
            ConnectionNotUpgradable, InvalidConnectionHeader, InvalidUpgradeHeader,
            InvalidWebSocketVersionHeader, MethodNotGet, WebSocketKeyHeaderMissing,
            WebSocketUpgradeRejection,
        },
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header, request::Parts},
    response::Response,
};
use futures_util::{Sink, SinkExt};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Bytes, Message,
        handshake::derive_accept_key,
        protocol::{
            Role, WebSocketConfig,
            frame::{
                Frame,
                coding::{Data, OpCode},
            },
        },
    },
};

use super::inbound::InboundReader;
use crate::invocation::encoded::{EncodedJson, Piece};

type UpgradedIo = TokioIo<Upgraded>;

/// An upgraded worker connection: the engine reads frames from it with
/// [`InboundReader`] and writes messages to it through tungstenite.
pub(crate) struct WorkerSocket {
    pub(crate) reader: InboundReader<ReadHalf<UpgradedIo>>,
    pub(crate) writer: WebSocketStream<WriteOnly<WriteHalf<UpgradedIo>>>,
}

/// The write half of a connection, as the stream tungstenite writes to.
/// tungstenite reads its stream only when the engine polls it for messages,
/// which it never does, so reading reports end of stream.
pub(crate) struct WriteOnly<W>(W);

impl<W: Unpin> AsyncRead for WriteOnly<W> {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for WriteOnly<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
}

/// Payload bytes in each frame of an outbound JSON envelope larger than one
/// frame: 1 MiB, the fragment size the SDKs use toward the engine.
pub(crate) const JSON_FRAGMENT_BYTES: usize = 1024 * 1024;

/// The frames that carry one serialized JSON envelope to a worker.
///
/// An envelope up to [`JSON_FRAGMENT_BYTES`] is one text frame. A larger one
/// is one fragmented text message (RFC 6455 section 5.4): a non-final text
/// frame, then continuation frames, the last one final, each at most
/// [`JSON_FRAGMENT_BYTES`]. A boundary may split a multibyte UTF-8 character;
/// receivers validate the reassembled message, not each frame.
///
/// Fragmenting matters for two reasons. A receiver keeping tungstenite's
/// default 16 MiB `max_frame_size` (Rust SDK 0.24.4 and older) rejects a
/// larger single frame and drops the connection, failing everything in flight
/// on it. And tungstenite's write buffer keeps the capacity of the largest
/// frame it has written until the connection closes, so with one frame per
/// envelope every connection held as much memory as the largest envelope ever
/// sent to it.
pub(crate) fn json_frames(payload: String) -> Vec<Message> {
    if payload.len() <= JSON_FRAGMENT_BYTES {
        return vec![Message::Text(payload.into())];
    }

    let payload = Bytes::from(payload);
    (0..payload.len())
        .step_by(JSON_FRAGMENT_BYTES)
        .map(|offset| {
            let end = (offset + JSON_FRAGMENT_BYTES).min(payload.len());
            let opcode = if offset == 0 {
                Data::Text
            } else {
                Data::Continue
            };
            Message::Frame(Frame::message(
                payload.slice(offset..end),
                OpCode::Data(opcode),
                end == payload.len(),
            ))
        })
        .collect()
}

/// Queues one serialized JSON envelope on `sink` as [`json_frames`], without
/// flushing: the connection's writer queues every message waiting for it,
/// then flushes them together. That single writer task calls it, so no other
/// data frame can land between the fragments of a message.
pub(crate) async fn feed_json<S>(sink: &mut S, payload: String) -> Result<(), S::Error>
where
    S: Sink<Message> + Unpin,
{
    for frame in json_frames(payload) {
        sink.feed(frame).await?;
    }
    Ok(())
}

/// The frames that carry one JSON envelope kept in pieces ([`EncodedJson`])
/// to a worker: the frames [`json_frames`] makes of its text, byte for byte,
/// each made when the writer queues it.
///
/// A frame that lies within one piece borrows it, so the text an event's
/// activations share (its payloads) is sent from where it is instead of
/// copied into each activation's message. A frame that spans pieces is
/// joined when it is made, which bounds the copy to one frame: the whole
/// envelope when it fits in one frame, as it is sent today, or a fragment of
/// a larger one that straddles a piece boundary. tungstenite copies every
/// frame into its write buffer in any case.
pub(crate) fn encoded_frames(envelope: EncodedJson) -> EncodedFrames {
    let len = envelope.len();
    if len <= JSON_FRAGMENT_BYTES {
        return EncodedFrames {
            whole: Some(envelope.into_text()),
            pieces: Vec::new().into_iter(),
            current: Bytes::new(),
            len,
            offset: len,
        };
    }
    EncodedFrames {
        whole: None,
        pieces: envelope.into_pieces(),
        current: Bytes::new(),
        len,
        offset: 0,
    }
}

/// The frames of one envelope ([`encoded_frames`]), made one at a time.
pub(crate) struct EncodedFrames {
    /// An envelope sent as one frame, joined.
    whole: Option<String>,
    /// The pieces not framed yet.
    pieces: std::vec::IntoIter<Piece>,
    /// What is left of the piece being framed.
    current: Bytes,
    len: usize,
    /// Bytes of the envelope framed so far.
    offset: usize,
}

impl EncodedFrames {
    /// The next `want` bytes of the envelope: borrowed from the piece they
    /// lie in, or joined when they span pieces.
    fn take(&mut self, want: usize) -> Bytes {
        if self.fill() && self.current.len() >= want {
            return self.current.split_to(want);
        }
        let mut joined = Vec::with_capacity(want);
        while joined.len() < want && self.fill() {
            let n = (want - joined.len()).min(self.current.len());
            joined.extend_from_slice(&self.current[..n]);
            self.current = self.current.slice(n..);
        }
        debug_assert_eq!(joined.len(), want, "the pieces add up to the length");
        Bytes::from(joined)
    }

    /// Makes `current` the rest of a piece with bytes left; false when no
    /// piece has any.
    fn fill(&mut self) -> bool {
        while self.current.is_empty() {
            match self.pieces.next() {
                Some(piece) => self.current = piece_bytes(piece),
                None => return false,
            }
        }
        true
    }
}

impl Iterator for EncodedFrames {
    type Item = Message;

    fn next(&mut self) -> Option<Message> {
        if let Some(text) = self.whole.take() {
            return Some(Message::Text(text.into()));
        }
        if self.offset >= self.len {
            return None;
        }
        let end = (self.offset + JSON_FRAGMENT_BYTES).min(self.len);
        let payload = self.take(end - self.offset);
        let opcode = if self.offset == 0 {
            Data::Text
        } else {
            Data::Continue
        };
        self.offset = end;
        Some(Message::Frame(Frame::message(
            payload,
            OpCode::Data(opcode),
            end == self.len,
        )))
    }
}

/// A piece's bytes, not copied: an owned piece's buffer, or a shared piece
/// borrowed for as long as a frame holds it.
fn piece_bytes(piece: Piece) -> Bytes {
    match piece {
        Piece::Owned(text) => Bytes::from(text),
        Piece::Shared(text) => Bytes::from_owner(SharedText(text)),
    }
}

/// A shared piece as the payload of a frame.
struct SharedText(Arc<str>);

impl AsRef<[u8]> for SharedText {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

/// [`feed_json`] for an envelope kept in pieces: queues its
/// [`encoded_frames`] on `sink`, without flushing.
pub(crate) async fn feed_encoded<S>(sink: &mut S, envelope: EncodedJson) -> Result<(), S::Error>
where
    S: Sink<Message> + Unpin,
{
    for frame in encoded_frames(envelope) {
        sink.feed(frame).await?;
    }
    Ok(())
}

/// WebSocket upgrade for the worker endpoint. It accepts and rejects requests
/// exactly as axum's `WebSocketUpgrade` does on HTTP/1.1 (the only version the
/// worker listener serves), but hands the connection over as a
/// tokio-tungstenite stream, which can write individual frames.
pub(crate) struct WorkerSocketUpgrade {
    max_message_size: usize,
    sec_websocket_key: HeaderValue,
    on_upgrade: OnUpgrade,
}

impl<S> FromRequestParts<S> for WorkerSocketUpgrade
where
    S: Send + Sync,
{
    type Rejection = WebSocketUpgradeRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if parts.method != Method::GET {
            return Err(MethodNotGet::default().into());
        }
        if !header_contains(&parts.headers, header::CONNECTION, "upgrade") {
            return Err(InvalidConnectionHeader::default().into());
        }
        if !header_eq(&parts.headers, header::UPGRADE, "websocket") {
            return Err(InvalidUpgradeHeader::default().into());
        }
        let sec_websocket_key = parts
            .headers
            .get(header::SEC_WEBSOCKET_KEY)
            .ok_or_else(WebSocketKeyHeaderMissing::default)?
            .clone();
        if !header_eq(&parts.headers, header::SEC_WEBSOCKET_VERSION, "13") {
            return Err(InvalidWebSocketVersionHeader::default().into());
        }
        let on_upgrade = parts
            .extensions
            .remove::<OnUpgrade>()
            .ok_or_else(ConnectionNotUpgradable::default)?;

        Ok(Self {
            max_message_size: super::MAX_JSON_MESSAGE_BYTES,
            sec_websocket_key,
            on_upgrade,
        })
    }
}

impl WorkerSocketUpgrade {
    /// Largest message the engine reads from the worker, as one frame or as
    /// fragments. A larger one is dropped (see [`InboundReader`]).
    pub(crate) fn max_message_size(mut self, max: usize) -> Self {
        self.max_message_size = max;
        self
    }

    /// Answers `101 Switching Protocols` and runs `callback` with the
    /// connection once the client has switched.
    pub(crate) fn on_upgrade<C, Fut>(self, callback: C) -> Response
    where
        C: FnOnce(WorkerSocket) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let on_upgrade = self.on_upgrade;
        let max_message_size = self.max_message_size;
        iii_compose_base::task::spawn(async move {
            let upgraded = match on_upgrade.await {
                Ok(upgraded) => upgraded,
                Err(err) => {
                    tracing::debug!(error = ?err, "worker WebSocket upgrade failed");
                    return;
                }
            };
            let (read, write) = tokio::io::split(TokioIo::new(upgraded));
            let writer = WebSocketStream::from_raw_socket(
                WriteOnly(write),
                Role::Server,
                Some(WebSocketConfig::default()),
            )
            .await;
            callback(WorkerSocket {
                reader: InboundReader::new(read, max_message_size),
                writer,
            })
            .await;
        });

        Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::CONNECTION, HeaderValue::from_static("upgrade"))
            .header(header::UPGRADE, HeaderValue::from_static("websocket"))
            .header(
                header::SEC_WEBSOCKET_ACCEPT,
                derive_accept_key(self.sec_websocket_key.as_bytes()),
            )
            .body(Body::empty())
            .expect("static 101 response is valid")
    }
}

fn header_eq(headers: &HeaderMap, key: HeaderName, value: &'static str) -> bool {
    headers
        .get(&key)
        .is_some_and(|header| header.as_bytes().eq_ignore_ascii_case(value.as_bytes()))
}

fn header_contains(headers: &HeaderMap, key: HeaderName, value: &'static str) -> bool {
    headers
        .get(&key)
        .and_then(|header| std::str::from_utf8(header.as_bytes()).ok())
        .is_some_and(|header| header.to_ascii_lowercase().contains(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1024 * 1024;

    fn frame_parts(frames: &[Message]) -> Vec<(OpCode, bool, &[u8])> {
        frames
            .iter()
            .map(|frame| match frame {
                Message::Frame(frame) => (
                    frame.header().opcode,
                    frame.header().is_final,
                    frame.payload(),
                ),
                other => panic!("expected a raw data frame, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn envelope_up_to_one_fragment_is_a_single_text_frame() {
        for size in [0, 1, JSON_FRAGMENT_BYTES - 1, JSON_FRAGMENT_BYTES] {
            let payload = "x".repeat(size);
            let frames = json_frames(payload.clone());
            assert_eq!(frames.len(), 1, "size {size}");
            match &frames[0] {
                Message::Text(text) => assert_eq!(text.as_str(), payload),
                other => panic!("size {size}: expected a text frame, got {other:?}"),
            }
        }
    }

    #[test]
    fn larger_envelope_is_one_fragmented_text_message_of_1_mib_frames() {
        for size in [
            JSON_FRAGMENT_BYTES + 1,
            16 * MIB,
            16 * MIB + 1,
            40 * MIB + 7,
            crate::workers::worker::MAX_JSON_MESSAGE_BYTES,
        ] {
            let payload: String = (0..size)
                .map(|index| char::from(b'a' + (index % 26) as u8))
                .collect();
            let frames = json_frames(payload.clone());
            let parts = frame_parts(&frames);
            assert_eq!(
                parts.len(),
                size.div_ceil(JSON_FRAGMENT_BYTES),
                "size {size}"
            );
            for (index, (opcode, is_final, data)) in parts.iter().enumerate() {
                let last = index + 1 == parts.len();
                let expected_opcode = if index == 0 {
                    Data::Text
                } else {
                    Data::Continue
                };
                assert_eq!(
                    *opcode,
                    OpCode::Data(expected_opcode),
                    "size {size} frame {index}"
                );
                assert_eq!(*is_final, last, "size {size} frame {index}");
                assert!(data.len() <= JSON_FRAGMENT_BYTES);
                if !last {
                    assert_eq!(data.len(), JSON_FRAGMENT_BYTES);
                }
            }
            let reassembled: Vec<u8> = parts.iter().flat_map(|part| part.2).copied().collect();
            assert_eq!(reassembled, payload.as_bytes(), "size {size}");
        }
    }

    #[test]
    fn fragment_boundary_may_split_a_multibyte_character() {
        // "é" is 2 bytes and "😀" 4, so after a 1-byte prefix the first
        // 1 MiB boundary falls inside a character.
        let payload = format!("x{}", "é😀".repeat(400_000));
        assert!(!payload.is_char_boundary(JSON_FRAGMENT_BYTES));
        let frames = json_frames(payload.clone());
        let parts = frame_parts(&frames);
        assert!(parts.len() > 1);
        assert!(std::str::from_utf8(parts[0].2).is_err());
        let reassembled: Vec<u8> = parts.iter().flat_map(|part| part.2).copied().collect();
        assert_eq!(String::from_utf8(reassembled).unwrap(), payload);
    }

    /// An envelope of `head`, `shared` and `tail`, the middle one shared.
    fn in_pieces(head: &str, shared: &Arc<str>, tail: &str) -> EncodedJson {
        EncodedJson::shared(shared.clone()).enclosed(head.to_string(), tail)
    }

    fn letters(len: usize) -> String {
        (0..len)
            .map(|index| char::from(b'a' + (index % 26) as u8))
            .collect()
    }

    /// Whatever its pieces, an envelope goes out in the frames of its text:
    /// one text frame up to 1 MiB, 1 MiB fragments beyond, with piece
    /// boundaries inside, before, on and after fragment boundaries.
    #[test]
    fn an_envelope_in_pieces_has_the_frames_of_its_text() {
        let mut envelopes = Vec::new();
        for (head, shared, tail) in [
            (0, 0, 0),
            (10, 100, 5),
            (10, JSON_FRAGMENT_BYTES - 15, 5),
            (10, JSON_FRAGMENT_BYTES - 14, 5),
            (MIB, MIB, MIB),
            (MIB - 1, 2 * MIB + 2, 7),
            (300, 5 * MIB + 3, 40),
        ] {
            let shared: Arc<str> = Arc::from(letters(shared));
            envelopes.push(in_pieces(&letters(head), &shared, &letters(tail)));
        }
        // Two shared payloads, the piece between them inside one fragment.
        let input: Arc<str> = Arc::from(format!("\"{}\"", letters(MIB + 100)));
        let output: Arc<str> = Arc::from(format!("\"{}\"", letters(2 * MIB)));
        let mut writer = crate::invocation::encoded::ObjectWriter::new();
        writer.field("observer_id", &"o-1");
        writer.shared_field("input", &input);
        writer.field("status", &"success");
        writer.shared_field("output", &output);
        envelopes.push(writer.finish().enclosed("{\"data\":".to_string(), "}"));
        // Multibyte characters split by fragment boundaries.
        let shared: Arc<str> = Arc::from("\u{e9}\u{1f600}".repeat(600_000));
        envelopes.push(in_pieces("x", &shared, "\u{e9}"));

        for envelope in envelopes {
            let len = envelope.len();
            let expected = json_frames(envelope.clone().into_text());
            let frames: Vec<Message> = encoded_frames(envelope).collect();
            assert!(frames == expected, "length {len}");
        }
    }

    /// Frames that lie within a shared piece borrow it: the queued envelope
    /// and its frames hold the shared text, not a copy of it.
    #[test]
    fn frames_within_a_shared_piece_borrow_it() {
        let shared: Arc<str> = Arc::from("s".repeat(3 * MIB + 10));
        let start = shared.as_ptr() as usize;
        let text = start..start + shared.len();
        let frames: Vec<Message> = encoded_frames(in_pieces("{\"data\":", &shared, "}")).collect();
        let borrowed: Vec<bool> = frame_parts(&frames)
            .iter()
            .map(|(_, _, data)| text.contains(&(data.as_ptr() as usize)))
            .collect();
        // The first frame starts in the head and the last ends in the tail:
        // those two are joined. The two between lie in the shared text.
        assert_eq!(borrowed, [false, true, true, false]);
        assert_eq!(Arc::strong_count(&shared), 2);
        drop(frames);
        assert_eq!(Arc::strong_count(&shared), 1);
    }

    mod connection {
        use std::{net::SocketAddr, sync::Arc, time::Duration};

        use futures_util::StreamExt;
        use serde_json::Value;
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::{Error, Message, protocol::WebSocketConfig};
        use uuid::Uuid;

        use super::{JSON_FRAGMENT_BYTES, MIB};
        use crate::{
            engine::{Engine, Outbound},
            protocol,
            workers::worker::{
                AppState, MAX_JSON_FRAME_BYTES, MAX_JSON_MESSAGE_BYTES, WorkerManagerConfig,
                worker_router,
            },
        };

        type Client = tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >;

        async fn serve() -> (SocketAddr, Arc<Engine>) {
            crate::workers::observability::metrics::ensure_default_meter();
            let engine = Arc::new(Engine::new());
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let state = AppState {
                engine: engine.clone(),
                config: Arc::new(WorkerManagerConfig::default()),
                shutdown_rx,
            };
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _shutdown_tx = shutdown_tx;
                let app = worker_router(state).into_make_service_with_connect_info::<SocketAddr>();
                axum::serve(listener, app).await.unwrap();
            });
            (address, engine)
        }

        async fn next_json(client: &mut Client) -> Result<Value, Error> {
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(60), client.next())
                    .await
                    .expect("timed out waiting for the engine")
                    .expect("connection ended")?;
                match frame {
                    Message::Text(text) => return Ok(serde_json::from_str(&text).unwrap()),
                    Message::Ping(_) | Message::Pong(_) => continue,
                    other => panic!("unexpected frame {other:?}"),
                }
            }
        }

        /// Connects a worker whose WebSocket reads with `config`, then sends it
        /// one `invocationresult` carrying `result`, with the receive limit
        /// raised to 64 MiB as for a target the engine classifies 64 MiB.
        async fn deliver(config: WebSocketConfig, result: &str) -> (Client, Result<Value, Error>) {
            let (address, engine) = serve().await;
            let (mut client, _) = tokio_tungstenite::connect_async_with_config(
                format!("ws://{address}/"),
                Some(config),
                true,
            )
            .await
            .unwrap();
            let registered = next_json(&mut client).await.unwrap();
            assert_eq!(registered["type"], "workerregistered");
            let worker_id: Uuid = registered["worker_id"].as_str().unwrap().parse().unwrap();
            let worker = engine.worker_registry.get_worker(&worker_id).unwrap();
            worker
                .receive_message_limit
                .store(MAX_JSON_MESSAGE_BYTES, std::sync::atomic::Ordering::Relaxed);

            let invocation_id = Uuid::new_v4();
            worker
                .channel
                .send(Outbound::Protocol(protocol::Message::InvocationResult {
                    invocation_id,
                    function_id: "test::large".to_string(),
                    result: Some(Value::String(result.to_string())),
                    error: None,
                    traceparent: None,
                    baggage: None,
                    matched: None,
                    delivered: false,
                }))
                .await
                .unwrap();
            let received = next_json(&mut client).await;
            if let Ok(message) = &received {
                assert_eq!(message["invocation_id"], invocation_id.to_string());
            }
            (client, received)
        }

        #[tokio::test]
        async fn upgrade_rejects_requests_as_axum_does() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (address, _engine) = serve().await;
            let key = "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
            let cases = [
                (
                    String::new(),
                    "400 Bad Request",
                    "Connection header did not include 'upgrade'",
                ),
                (
                    "Connection: Upgrade\r\nUpgrade: h2c\r\n".to_string(),
                    "400 Bad Request",
                    "`Upgrade` header did not include 'websocket'",
                ),
                (
                    "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
                        .to_string(),
                    "400 Bad Request",
                    "`Sec-WebSocket-Key` header missing",
                ),
                (
                    format!(
                        "Connection: Upgrade\r\nUpgrade: websocket\r\n{key}Sec-WebSocket-Version: 8\r\n"
                    ),
                    "400 Bad Request",
                    "`Sec-WebSocket-Version` header did not include '13'",
                ),
            ];
            for (headers, status, body) in cases {
                let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
                stream
                    .write_all(
                        format!("GET / HTTP/1.1\r\nHost: engine\r\n{headers}\r\n").as_bytes(),
                    )
                    .await
                    .unwrap();
                let mut response = Vec::new();
                let mut buffer = [0u8; 1024];
                while !String::from_utf8_lossy(&response).contains(body) {
                    let read =
                        tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
                            .await
                            .unwrap_or_else(|_| {
                                panic!("no {body:?} in {:?}", String::from_utf8_lossy(&response))
                            })
                            .unwrap();
                    assert!(read > 0, "closed: {:?}", String::from_utf8_lossy(&response));
                    response.extend_from_slice(&buffer[..read]);
                }
                let response = String::from_utf8_lossy(&response);
                assert!(
                    response.starts_with(&format!("HTTP/1.1 {status}\r\n")),
                    "{response}"
                );
            }
        }

        /// The read limits of tokio-tungstenite's defaults, which Rust SDK
        /// 0.24.4 and older connect with.
        fn tungstenite_defaults() -> WebSocketConfig {
            WebSocketConfig::default()
                .max_frame_size(Some(MAX_JSON_FRAME_BYTES))
                .max_message_size(Some(MAX_JSON_MESSAGE_BYTES))
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn worker_with_16_mib_frame_limit_receives_40_mib_message_and_stays_connected() {
            let payload = "x".repeat(40 * MIB);
            let (mut client, received) = deliver(tungstenite_defaults(), &payload).await;
            let message = received.expect("a 16 MiB frame limit must not reject the message");
            assert_eq!(message["result"].as_str().unwrap().len(), payload.len());
            assert!(message["result"] == payload.as_str());

            // The connection is still usable afterwards.
            futures_util::SinkExt::send(&mut client, Message::Ping(b"alive".to_vec().into()))
                .await
                .unwrap();
            let pong = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(pong, Message::Pong(b"alive".to_vec().into()));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn large_message_arrives_in_frames_of_at_most_1_mib_and_reassembles_exactly() {
            // A reader that refuses any frame over 1 MiB still receives the
            // whole 40 MiB message, so every frame was at most 1 MiB. "é😀"
            // repeats every 6 bytes while 1 MiB boundaries advance by 4 (mod
            // 6), so some boundary splits a character whatever the offset of
            // the result inside the envelope.
            let config = WebSocketConfig::default()
                .max_frame_size(Some(JSON_FRAGMENT_BYTES))
                .max_message_size(Some(MAX_JSON_MESSAGE_BYTES));
            let payload = "é😀".repeat(40 * MIB / 6);
            let (_client, received) = deliver(config, &payload).await;
            let message = received.expect("every frame must fit in 1 MiB");
            assert!(message["result"] == payload.as_str());
        }

        /// The text of the next data message, reassembled from its frames.
        async fn next_text(client: &mut Client) -> String {
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(60), client.next())
                    .await
                    .expect("timed out waiting for the engine")
                    .expect("connection ended")
                    .expect("a valid message");
                match frame {
                    Message::Text(text) => return text.as_str().to_string(),
                    Message::Ping(_) | Message::Pong(_) => continue,
                    other => panic!("unexpected frame {other:?}"),
                }
            }
        }

        /// A worker reassembles an activation the engine kept in pieces into
        /// the text it was sent before: whole when small, and from fragments
        /// of at most 1 MiB, multibyte characters split, when larger.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn worker_reassembles_an_activation_in_pieces_into_the_same_text() {
            use crate::invocation::encoded::ObjectWriter;

            let (address, engine) = serve().await;
            let config = WebSocketConfig::default()
                .max_frame_size(Some(JSON_FRAGMENT_BYTES))
                .max_message_size(Some(MAX_JSON_MESSAGE_BYTES));
            let (mut client, _) = tokio_tungstenite::connect_async_with_config(
                format!("ws://{address}/"),
                Some(config),
                true,
            )
            .await
            .unwrap();
            let registered = next_json(&mut client).await.unwrap();
            let worker_id: Uuid = registered["worker_id"].as_str().unwrap().parse().unwrap();
            let worker = engine.worker_registry.get_worker(&worker_id).unwrap();
            worker
                .receive_message_limit
                .store(MAX_JSON_MESSAGE_BYTES, std::sync::atomic::Ordering::Relaxed);

            for blob in ["x".repeat(4096), "\u{e9}\u{1f600}".repeat(3 * MIB / 6)] {
                let input: Arc<str> = Arc::from(serde_json::json!({ "blob": blob }).to_string());
                let mut data = ObjectWriter::new();
                data.field("observer_id", &"o-1");
                data.shared_field("input", &input);
                data.field("duration_ms", &1.5);
                let invocation_id = Uuid::new_v4();
                let frame = protocol::invoke_frame(
                    Some(invocation_id),
                    "test::target",
                    data.finish(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                // The text the engine wrote before it kept frames in pieces.
                let before = format!(
                    r#"{{"type":"invokefunction","invocation_id":"{invocation_id}","function_id":"test::target","data":{{"observer_id":"o-1","input":{input},"duration_ms":1.5}}}}"#
                );
                worker
                    .channel
                    .send(Outbound::Invoke {
                        invocation_id: Some(invocation_id),
                        frame,
                    })
                    .await
                    .unwrap();
                let received = next_text(&mut client).await;
                assert_eq!(received.len(), before.len());
                assert!(received == before, "{} bytes", before.len());
            }
        }

        /// Connects a raw worker; returns it with its worker id.
        async fn connect(address: SocketAddr) -> (Client, Uuid) {
            let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/"))
                .await
                .unwrap();
            let registered = next_json(&mut client).await.unwrap();
            assert_eq!(registered["type"], "workerregistered");
            let worker_id = registered["worker_id"].as_str().unwrap().parse().unwrap();
            (client, worker_id)
        }

        /// Sends `envelope` as one text frame, or fragmented at 1 MiB as the
        /// SDKs do.
        async fn send_envelope(client: &mut Client, envelope: String, fragmented: bool) {
            use futures_util::SinkExt;
            if fragmented {
                for frame in super::json_frames(envelope) {
                    client.send(frame).await.unwrap();
                }
            } else {
                client.send(Message::text(envelope)).await.unwrap();
            }
        }

        /// An `invokefunction` whose `data.blob` is `blob_len` bytes.
        fn invoke(invocation_id: Uuid, function_id: &str, blob_len: usize) -> String {
            format!(
                r#"{{"type":"invokefunction","invocation_id":"{invocation_id}","function_id":"{function_id}","data":{{"blob":"{}"}}}}"#,
                "x".repeat(blob_len)
            )
        }

        /// `test::size` returns the length of `data.blob`.
        fn register_size_function(engine: &Engine) {
            use crate::{
                engine::{EngineTrait, Handler, RegisterFunctionRequest},
                function::FunctionResult,
            };
            engine.register_function_handler(
                RegisterFunctionRequest {
                    function_id: "test::size".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                },
                Handler::new(|input: Value| async move {
                    let len = input["blob"].as_str().map_or(0, str::len);
                    FunctionResult::Success(Some(serde_json::json!(len)))
                }),
            );
        }

        async fn result_for(client: &mut Client, invocation_id: Uuid) -> Value {
            loop {
                let message = next_json(client).await.expect("connection stays open");
                if message["type"] == "invocationresult"
                    && message["invocation_id"] == invocation_id.to_string()
                {
                    return message;
                }
            }
        }

        fn assert_payload_too_large(result: &Value, size: usize) {
            assert_eq!(result["error"]["code"], "payload_too_large", "{result}");
            let message = result["error"]["message"].as_str().unwrap();
            assert!(
                message.contains(&format!("{size} bytes"))
                    && message.contains(&MAX_JSON_MESSAGE_BYTES.to_string())
                    && message.contains("Use streams for larger payloads")
                    && message.contains("creating-workers/streaming#payload-size"),
                "{message}"
            );
            assert!(result["result"].is_null(), "{result}");
        }

        /// Pings and waits for the pong, skipping other frames.
        async fn ping(client: &mut Client, payload: &'static [u8]) {
            use futures_util::SinkExt;
            client
                .send(Message::Ping(payload.to_vec().into()))
                .await
                .unwrap();
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(10), client.next())
                    .await
                    .expect("pong in time")
                    .expect("connection open")
                    .expect("valid frame");
                match frame {
                    Message::Pong(data) if data.as_ref() == payload => return,
                    Message::Text(_) | Message::Ping(_) | Message::Pong(_) => continue,
                    other => panic!("unexpected frame {other:?}"),
                }
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn single_20_mib_frame_invoke_is_processed() {
            // SDKs older than 0.24.5 send a message over 16 MiB as one frame.
            let (address, engine) = serve().await;
            register_size_function(&engine);
            let (mut client, _) = connect(address).await;
            let invocation_id = Uuid::new_v4();
            send_envelope(
                &mut client,
                invoke(invocation_id, "test::size", 20 * MIB),
                false,
            )
            .await;
            let result = result_for(&mut client, invocation_id).await;
            assert_eq!(result["result"], 20 * MIB, "{result}");
        }

        async fn oversized_invoke_is_answered_and_the_connection_stays(fragmented: bool) {
            let (address, engine) = serve().await;
            register_size_function(&engine);
            let (mut client, _) = connect(address).await;
            let invocation_id = Uuid::new_v4();
            let envelope = invoke(invocation_id, "test::size", 65 * MIB);
            let size = envelope.len();
            send_envelope(&mut client, envelope, fragmented).await;

            let result = result_for(&mut client, invocation_id).await;
            assert_payload_too_large(&result, size);
            assert_eq!(result["function_id"], "test::size");

            // A small call on the same connection still works.
            let small = Uuid::new_v4();
            send_envelope(&mut client, invoke(small, "test::size", 10), false).await;
            assert_eq!(result_for(&mut client, small).await["result"], 10);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn fragmented_65_mib_invoke_gets_payload_too_large_and_the_connection_stays() {
            oversized_invoke_is_answered_and_the_connection_stays(true).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn single_65_mib_frame_invoke_gets_payload_too_large_and_the_connection_stays() {
            oversized_invoke_is_answered_and_the_connection_stays(false).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn oversized_invocation_result_gives_the_caller_payload_too_large() {
            use serde_json::json;

            let (address, engine) = serve().await;
            let (mut target, target_id) = connect(address).await;
            let announce = json!({
                "type": "invokefunction",
                "function_id": "engine::workers::register",
                "data": { "runtime": "test", "version": "0.25.0", "name": "target" },
                "action": { "type": "void" },
            });
            send_envelope(&mut target, announce.to_string(), false).await;
            let register = json!({ "type": "registerfunction", "id": "test::big" });
            send_envelope(&mut target, register.to_string(), false).await;
            tokio::time::timeout(Duration::from_secs(10), async {
                while engine.functions.get("default", "test::big").is_none() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("test::big registered");

            let (mut caller, caller_id) = connect(address).await;
            let call_id = Uuid::new_v4();
            let call = json!({
                "type": "invokefunction",
                "invocation_id": call_id,
                "function_id": "test::big",
                "data": {},
            });
            send_envelope(&mut caller, call.to_string(), false).await;

            let forwarded = loop {
                let message = next_json(&mut target).await.unwrap();
                if message["type"] == "invokefunction" && message["function_id"] == "test::big" {
                    break message;
                }
            };
            let forwarded_id: Uuid = forwarded["invocation_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();

            // 65 MiB in Python's field order, `type` last: the engine finds
            // it at the end of the message.
            let result = format!(
                r#"{{"invocation_id":"{forwarded_id}","function_id":"test::big","result":"{}","type":"invocationresult"}}"#,
                "y".repeat(65 * MIB)
            );
            let size = result.len();
            send_envelope(&mut target, result, true).await;

            let answer = result_for(&mut caller, call_id).await;
            assert_payload_too_large(&answer, size);

            // Both sides let go of the invocation, and the target stays
            // connected.
            let target_worker = engine.worker_registry.get_worker(&target_id).unwrap();
            assert!(
                !target_worker
                    .invocations
                    .read()
                    .await
                    .contains(&forwarded_id)
            );
            let caller_worker = engine.worker_registry.get_worker(&caller_id).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while caller_worker.invocations.read().await.contains(&call_id) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the caller's invocation is released");
            ping(&mut target, b"target").await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ping_is_answered_while_an_oversized_message_is_dropped() {
            use futures_util::SinkExt;

            let (address, _engine) = serve().await;
            let (mut client, _) = connect(address).await;
            let invocation_id = Uuid::new_v4();
            let envelope = invoke(invocation_id, "test::size", 65 * MIB);
            let size = envelope.len();
            let mut frames = super::json_frames(envelope);
            let last = frames.pop().unwrap();
            // Every fragment but the last: the message is over the limit, and
            // the engine is discarding it.
            for frame in frames {
                client.send(frame).await.unwrap();
            }
            ping(&mut client, b"mid-message").await;
            client.send(last).await.unwrap();

            assert_payload_too_large(&result_for(&mut client, invocation_id).await, size);
            ping(&mut client, b"after").await;
        }
    }
}
