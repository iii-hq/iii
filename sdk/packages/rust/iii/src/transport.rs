//! WebSocket transport shared by the worker connection and the channel ends.

use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        Error, Message as WsMessage, client::IntoClientRequest, error::UrlError,
        handshake::client::Response, http::Uri, protocol::WebSocketConfig,
    },
};

use crate::protocol::{ENGINE_CAPABILITIES_HEADER, ENGINE_CAPABILITY_TCP_NODELAY};

/// A client WebSocket to the engine, over plain TCP or TLS.
pub(crate) type WsStream = WebSocketStream<MaybeTlsStream<HoldableTcp>>;

/// What opening a [`WsStream`] returns.
pub(crate) type WsConnectResult = Result<(WsStream, Response), Error>;

/// Read buffer of every socket to the engine. Before each read tungstenite
/// zero-fills the free part of its read buffer, up to this size (128 KiB by
/// default), so each open socket kept 128 KiB resident and paid a 128 KiB
/// `memset` per read. A worker that serves HTTP holds a channel socket per
/// request in flight. A larger frame still grows the buffer to fit; it is read
/// in pieces of this size, as the engine's own `WS_READ_BUFFER_BYTES`.
pub(crate) const READ_BUFFER_BYTES: usize = 8 * 1024;

/// Opens a WebSocket to the engine and negotiates `TCP_NODELAY` with it (see
/// [`negotiate_nodelay`]). The socket connects with Nagle on.
pub(crate) async fn connect<R>(request: R, config: Option<WebSocketConfig>) -> WsConnectResult
where
    R: IntoClientRequest + Unpin,
{
    let config = config
        .unwrap_or_default()
        .read_buffer_size(READ_BUFFER_BYTES);
    let request = request.into_client_request()?;
    let (host, port) = address(request.uri())?;
    let tcp = TcpStream::connect((host.as_str(), port)).await?;
    let (stream, response) =
        client_async_tls_with_config(request, HoldableTcp::new(tcp), Some(config), None).await?;
    let tcp_nodelay = negotiate_nodelay(&stream, &response);
    tracing::debug!(tcp_nodelay, "connected to the engine");
    Ok((stream, response))
}

/// The sending half of a connection.
pub(crate) struct WsTx {
    sink: SplitSink<WsStream, WsMessage>,
    hold: Option<Hold>,
    can_take_back: bool,
}

/// Splits a connection for one task to send and receive on.
pub(crate) fn split(stream: WsStream) -> (WsTx, SplitStream<WsStream>) {
    let hold = Hold::of(&stream);
    // TLS counts its records: one left out breaks every one after it.
    let can_take_back = matches!(stream.get_ref(), MaybeTlsStream::Plain(_));
    let (sink, stream) = stream.split();
    let sender = WsTx {
        sink,
        hold,
        can_take_back,
    };
    (sender, stream)
}

impl WsTx {
    /// Sends one message; the system has it all on return.
    pub(crate) async fn send(&mut self, message: WsMessage) -> Result<(), Error> {
        self.sink.send(message).await
    }

    pub(crate) async fn close(&mut self) -> Result<(), Error> {
        self.sink.close().await
    }

    /// Ends the writes after a [`send`](Self::send) that failed or was given
    /// up: a later one, and the close, would send the rest of its message.
    pub(crate) fn fail(&self) {
        if let Some(hold) = &self.hold {
            hold.fail();
        }
    }

    /// Whether [`send_as_one`](Self::send_as_one) works on this connection.
    pub(crate) fn can_hold(&self) -> bool {
        self.hold.is_some()
    }

    /// Whether [`send_as_one`](Self::send_as_one) can take back messages that
    /// the system did not begin to take: not over TLS, once they are encrypted.
    pub(crate) fn can_take_back(&self) -> bool {
        self.can_take_back
    }

    /// Sends messages in order, in one write if the system takes it whole;
    /// returns how many were sent.
    ///
    /// When the system has no room for all of them, the ones after the message
    /// it is in the middle of are taken back, if they
    /// [can be](Self::can_take_back): whether they still go out may have
    /// changed once there is room.
    ///
    /// With an error comes the number of messages the system had taken whole:
    /// what [`send`](Self::send) in a loop would have sent before failing. The
    /// connection writes nothing after it, not even to close.
    pub(crate) async fn send_as_one(
        &mut self,
        messages: impl Iterator<Item = WsMessage>,
        timeout: Duration,
    ) -> Result<usize, (usize, SendError)> {
        let hold = self.hold.clone().unwrap_or_default();
        let mut ends = Vec::with_capacity(messages.size_hint().1.unwrap_or(0));
        hold.hold();
        let sent = tokio::time::timeout(timeout, async {
            for message in messages {
                self.sink.send(message).await?;
                ends.push(hold.accepted());
            }
            hold.release();
            let mut flush = self.sink.flush();
            if let Poll::Ready(flushed) = futures_util::poll!(&mut flush) {
                return flushed;
            }
            if self.can_take_back {
                let whole = ends.iter().filter(|end| **end <= hold.written()).count();
                ends.truncate(whole + 1);
                if let Some(end) = ends.last() {
                    hold.take_back(*end);
                }
            }
            flush.await
        })
        .await;
        hold.release();
        let error = match sent {
            Ok(Ok(())) => return Ok(ends.len()),
            Ok(Err(error)) => SendError::Socket(error),
            Err(_) => SendError::Timeout,
        };
        hold.fail();
        let written = hold.written();
        Err((ends.iter().filter(|end| **end <= written).count(), error))
    }
}

/// Why messages were not sent.
#[derive(Debug)]
pub(crate) enum SendError {
    Socket(Error),
    Timeout,
}

/// The host and port of a `ws://` or `wss://` address.
fn address(uri: &Uri) -> Result<(String, u16), Error> {
    let host = uri.host().ok_or(Error::Url(UrlError::NoHostName))?;
    // An IPv6 address is resolved without its brackets.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = match (uri.port_u16(), uri.scheme_str()) {
        (Some(port), _) => port,
        (None, Some("ws")) => 80,
        (None, Some("wss")) => 443,
        (None, _) => return Err(Error::Url(UrlError::UnsupportedUrlScheme)),
    };
    Ok((host.to_string(), port))
}

/// A TCP stream whose writes can be held back and sent as one (see [`Hold`]).
///
/// It lies under the WebSocket and under TLS, so what it holds and counts are
/// the bytes of the wire.
#[derive(Debug)]
pub(crate) struct HoldableTcp {
    tcp: TcpStream,
    /// Held bytes, from `sent` on.
    held: Vec<u8>,
    sent: usize,
    hold: Hold,
}

/// Holds back the writes of one connection.
///
/// While they are held every write succeeds at once, into memory, and a flush
/// does nothing. The first flush after [`release`](Self::release) writes all
/// of it. The counts say which messages a connection that failed meanwhile
/// had taken: those that end at or before [`written`](Self::written).
#[derive(Debug, Clone, Default)]
pub(crate) struct Hold(Arc<HoldState>);

#[derive(Debug, Default)]
struct HoldState {
    held: AtomicBool,
    accepted: AtomicU64,
    written: AtomicU64,
    /// Held bytes to forget, at the end of what is held.
    taken_back: AtomicU64,
    failed: AtomicBool,
}

impl Hold {
    /// The hold of `stream`; `None` for a TLS backend this SDK does not use.
    pub(crate) fn of(stream: &WsStream) -> Option<Self> {
        holdable(stream).map(|tcp| tcp.hold.clone())
    }

    pub(crate) fn hold(&self) {
        self.0.held.store(true, Ordering::Relaxed);
    }

    pub(crate) fn release(&self) {
        self.0.held.store(false, Ordering::Relaxed);
    }

    /// The bytes given to the stream since it opened, held ones included.
    pub(crate) fn accepted(&self) -> u64 {
        self.0.accepted.load(Ordering::Relaxed)
    }

    /// The bytes the system took since the stream opened.
    pub(crate) fn written(&self) -> u64 {
        self.0.written.load(Ordering::Relaxed)
    }

    /// Forgets what was accepted after `end`, still held: the next flush
    /// doesn't write it.
    fn take_back(&self, end: u64) {
        let extra = self.accepted() - end;
        self.0.accepted.store(end, Ordering::Relaxed);
        self.0.taken_back.store(extra, Ordering::Relaxed);
    }

    /// Ends the writes of the connection: the messages still held were
    /// reported as not sent, so they must not go out with a later write.
    fn fail(&self) {
        self.0.failed.store(true, Ordering::Relaxed);
    }

    fn has_failed(&self) -> bool {
        self.0.failed.load(Ordering::Relaxed)
    }

    // The stream and its connection's loop are on one task: nothing is
    // ordered by these counts.
    fn is_held(&self) -> bool {
        self.0.held.load(Ordering::Relaxed)
    }

    fn accept(&self, bytes: usize) {
        self.0.accepted.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn wrote(&self, bytes: usize) {
        self.0.written.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Bytes that went straight to the system.
    fn passed(&self, bytes: usize) {
        self.accept(bytes);
        self.wrote(bytes);
    }
}

/// A buffer that held more than this is not kept for the next hold.
const KEPT_HELD_BYTES: usize = 64 * 1024;

impl HoldableTcp {
    fn new(tcp: TcpStream) -> Self {
        Self {
            tcp,
            held: Vec::new(),
            sent: 0,
            hold: Hold::default(),
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.hold.has_failed() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }

    fn keep(&mut self, bufs: &[io::IoSlice<'_>]) -> usize {
        let before = self.held.len();
        for buf in bufs {
            self.held.extend_from_slice(buf);
        }
        let kept = self.held.len() - before;
        self.hold.accept(kept);
        kept
    }

    /// Writes what was held, before anything that comes after it.
    fn poll_held(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let taken_back = self.hold.0.taken_back.swap(0, Ordering::Relaxed);
        self.held.truncate(self.held.len() - taken_back as usize);
        while self.sent < self.held.len() {
            let wrote = ready!(Pin::new(&mut self.tcp).poll_write(cx, &self.held[self.sent..]))?;
            if wrote == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.sent += wrote;
            self.hold.wrote(wrote);
        }
        self.sent = 0;
        if self.held.capacity() > KEPT_HELD_BYTES {
            self.held = Vec::new();
        } else {
            self.held.clear();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for HoldableTcp {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for HoldableTcp {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check()?;
        if this.hold.is_held() {
            return Poll::Ready(Ok(this.keep(&[io::IoSlice::new(buf)])));
        }
        ready!(this.poll_held(cx))?;
        let wrote = ready!(Pin::new(&mut this.tcp).poll_write(cx, buf))?;
        this.hold.passed(wrote);
        Poll::Ready(Ok(wrote))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check()?;
        if this.hold.is_held() {
            return Poll::Ready(Ok(this.keep(bufs)));
        }
        ready!(this.poll_held(cx))?;
        let wrote = ready!(Pin::new(&mut this.tcp).poll_write_vectored(cx, bufs))?;
        this.hold.passed(wrote);
        Poll::Ready(Ok(wrote))
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check()?;
        if this.hold.is_held() {
            return Poll::Ready(Ok(()));
        }
        ready!(this.poll_held(cx))?;
        Pin::new(&mut this.tcp).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.hold.has_failed() {
            ready!(this.poll_held(cx))?;
        }
        Pin::new(&mut this.tcp).poll_shutdown(cx)
    }
}

/// The TCP stream of a connection, under its TLS if it has any.
fn holdable(stream: &WsStream) -> Option<&HoldableTcp> {
    match stream.get_ref() {
        MaybeTlsStream::Plain(tcp) => Some(tcp),
        MaybeTlsStream::Rustls(tls) => Some(tls.get_ref().0),
        _ => None,
    }
}

/// Disables Nagle on this end only when the engine advertised
/// [`ENGINE_CAPABILITY_TCP_NODELAY`], i.e. its own end already has
/// `TCP_NODELAY` (MOT-5377). Invocations and results are small frames, and
/// with Nagle on a second small write waits for the peer's delayed ACK
/// (~40 ms on Linux). With Nagle on the engine's end alone, a worker that
/// answers immediately leaves the engine's next small write waiting for that
/// ACK, which measured slower than keeping Nagle on both ends. Returns whether
/// `TCP_NODELAY` is now set.
fn negotiate_nodelay(stream: &WsStream, response: &Response) -> bool {
    if !engine_has_capability(response, ENGINE_CAPABILITY_TCP_NODELAY) {
        return false;
    }
    let Some(stream) = holdable(stream) else {
        tracing::debug!("unsupported TLS backend; keeping Nagle on");
        return false;
    };
    match stream.tcp.set_nodelay(true) {
        Ok(()) => true,
        Err(err) => {
            tracing::debug!(error = %err, "set_nodelay failed; small writes may stall");
            false
        }
    }
}

/// Whether the engine listed `capability` in [`ENGINE_CAPABILITIES_HEADER`].
fn engine_has_capability(response: &Response, capability: &str) -> bool {
    response
        .headers()
        .get_all(ENGINE_CAPABILITIES_HEADER)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case(capability))
}

/// A one-connection WebSocket server standing in for the engine, for tests.
#[cfg(test)]
pub(crate) mod test_engine {
    use std::net::SocketAddr;

    use tokio::{net::TcpStream, task::JoinHandle};
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream,
        tungstenite::handshake::server::{Request, Response},
    };

    use crate::protocol::{ENGINE_CAPABILITIES_HEADER, ENGINE_CAPABILITY_TCP_NODELAY};

    use super::WsStream;

    /// Accepts one WebSocket and, when `advertise` is set, lists
    /// `tcp-nodelay` in the upgrade response like a patched engine.
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite fixes the handshake callback's error type"
    )]
    pub(crate) async fn spawn(
        advertise: bool,
    ) -> (SocketAddr, JoinHandle<WebSocketStream<TcpStream>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_hdr_async(
                socket,
                move |_: &Request, mut response: Response| {
                    if advertise {
                        response.headers_mut().insert(
                            ENGINE_CAPABILITIES_HEADER,
                            ENGINE_CAPABILITY_TCP_NODELAY.parse().unwrap(),
                        );
                    }
                    Ok(response)
                },
            )
            .await
            .unwrap()
        });
        (address, server)
    }

    /// Whether the client end of `stream` has `TCP_NODELAY`.
    pub(crate) fn nodelay(stream: &WsStream) -> bool {
        let MaybeTlsStream::Plain(stream) = stream.get_ref() else {
            panic!("expected a plain TCP connection");
        };
        stream.tcp.nodelay().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use tokio_tungstenite::tungstenite::http;

    use super::*;

    #[tokio::test]
    async fn every_socket_reads_through_a_small_buffer() {
        let (address, server) = test_engine::spawn(false).await;
        // Not tungstenite's default (64 MiB): a `connect` that dropped the
        // caller's config would fail the second assertion.
        let limits = WebSocketConfig::default().max_message_size(Some(1 << 20));
        let (stream, _) = connect(format!("ws://{address}"), Some(limits))
            .await
            .unwrap();
        assert_eq!(stream.get_config().read_buffer_size, READ_BUFFER_BYTES);
        assert_eq!(
            stream.get_config().max_message_size,
            Some(1 << 20),
            "the caller's limits stay"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn held_messages_are_written_by_the_flush_after_the_release() {
        let (address, server) = test_engine::spawn(false).await;
        let (stream, _) = connect(format!("ws://{address}"), None).await.unwrap();
        let (mut tx, _rx) = split(stream);
        let mut engine = server.await.unwrap();
        let hold = tx.hold.clone().unwrap();
        let (accepted, written) = (hold.accepted(), hold.written());
        assert_eq!(accepted, written, "the handshake went straight through");

        hold.hold();
        for number in 0..3 {
            tx.send(WsMessage::Text(number.to_string().into()))
                .await
                .unwrap();
        }
        assert_eq!(hold.written(), written);
        // A frame of one byte: its header (2), its mask (4) and the byte.
        assert_eq!(hold.accepted(), accepted + 3 * 7);

        hold.release();
        tx.sink.flush().await.unwrap();
        assert_eq!(hold.written(), hold.accepted());
        for number in 0..3 {
            let message = engine.next().await.unwrap().unwrap();
            assert_eq!(message.to_text().unwrap(), number.to_string());
        }
    }

    /// The engine reads nothing until the write timed out. What it then gets is
    /// what was reported as sent, also after the close: with messages that can
    /// be taken back and, as over TLS, without.
    #[tokio::test]
    async fn a_close_after_a_failed_write_sends_nothing_that_was_held() {
        for can_take_back in [true, false] {
            let (address, server) = test_engine::spawn(false).await;
            let (stream, _) = connect(format!("ws://{address}"), None).await.unwrap();
            let (mut tx, rx) = split(stream);
            tx.can_take_back = can_take_back;
            let mut engine = server.await.unwrap();

            let message = WsMessage::Text("a".repeat(512 * 1024).into());
            let messages = std::iter::repeat_n(message, 64);
            let failed = tx.send_as_one(messages, Duration::from_millis(300)).await;
            let Err((sent, SendError::Timeout)) = failed else {
                panic!("the system took 32 MiB that nobody read: {failed:?}");
            };

            let reader = tokio::spawn(async move {
                let mut read = 0;
                while let Some(Ok(WsMessage::Text(_))) = engine.next().await {
                    read += 1;
                }
                read
            });
            let closed = tokio::time::timeout(Duration::from_secs(5), tx.close()).await;
            assert!(closed.expect("nothing to wait for").is_err());
            assert!(tx.send(WsMessage::Text("b".into())).await.is_err());
            drop((tx, rx));
            assert_eq!(reader.await.unwrap(), sent, "taken back: {can_take_back}");
        }
    }

    #[test]
    fn the_address_has_the_schemes_port_and_no_brackets() {
        for (url, expected) in [
            ("ws://engine", ("engine", 80)),
            ("wss://engine/path", ("engine", 443)),
            ("ws://127.0.0.1:49134", ("127.0.0.1", 49134)),
            ("ws://[::1]:49134", ("::1", 49134)),
        ] {
            let (host, port) = address(&url.parse().unwrap()).unwrap();
            assert_eq!((host.as_str(), port), expected, "{url}");
        }
        assert!(address(&"http://engine".parse().unwrap()).is_err());
        assert!(address(&"/no-host".parse().unwrap()).is_err());
    }

    fn response_with(values: &[&str]) -> Response {
        let mut builder = http::Response::builder();
        for value in values {
            builder = builder.header(ENGINE_CAPABILITIES_HEADER, *value);
        }
        builder.body(None).unwrap()
    }

    #[test]
    fn capability_found_in_a_single_token() {
        assert!(engine_has_capability(
            &response_with(&["tcp-nodelay"]),
            ENGINE_CAPABILITY_TCP_NODELAY
        ));
    }

    #[test]
    fn capability_found_in_a_list_regardless_of_case_and_spaces() {
        assert!(engine_has_capability(
            &response_with(&["other", "future, TCP-NoDelay "]),
            ENGINE_CAPABILITY_TCP_NODELAY
        ));
    }

    #[test]
    fn capability_absent_without_the_header() {
        assert!(!engine_has_capability(
            &response_with(&[]),
            ENGINE_CAPABILITY_TCP_NODELAY
        ));
    }

    #[test]
    fn similar_token_is_not_the_capability() {
        assert!(!engine_has_capability(
            &response_with(&["tcp-nodelay-v2"]),
            ENGINE_CAPABILITY_TCP_NODELAY
        ));
    }
}
