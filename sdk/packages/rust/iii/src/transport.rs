//! WebSocket transport shared by the worker connection and the channel ends.

use std::{
    io,
    pin::Pin,
    sync::LazyLock,
    task::{Context, Poll},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, UnixStream},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        Error, client::IntoClientRequest, error::UrlError, handshake::client::Response,
        protocol::WebSocketConfig,
    },
};

use crate::protocol::{ENGINE_CAPABILITIES_HEADER, ENGINE_CAPABILITY_TCP_NODELAY};

/// EXPERIMENT: the socket under the WebSocket, TCP or a Unix domain socket.
#[derive(Debug)]
pub(crate) enum EngineSocket {
    Tcp(TcpStream),
    Unix(UnixStream),
}

macro_rules! on_socket {
    ($self:ident, $socket:ident => $call:expr) => {
        match $self.get_mut() {
            EngineSocket::Tcp(inner) => {
                let $socket = Pin::new(inner);
                $call
            }
            EngineSocket::Unix(inner) => {
                let $socket = Pin::new(inner);
                $call
            }
        }
    };
}

impl AsyncRead for EngineSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        on_socket!(self, socket => socket.poll_read(cx, buf))
    }
}

impl AsyncWrite for EngineSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        on_socket!(self, socket => socket.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        on_socket!(self, socket => socket.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        on_socket!(self, socket => socket.poll_shutdown(cx))
    }
}

/// EXPERIMENT: `III_BENCH_UDS_PATH` sends every socket to the engine through
/// this Unix socket instead of the URL's host and port.
static UDS_PATH: LazyLock<Option<String>> =
    LazyLock::new(|| std::env::var("III_BENCH_UDS_PATH").ok());

fn env_bytes(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.parse().ok()
}

/// EXPERIMENT: send and receive buffer of a Unix socket, in bytes.
static UDS_BUFFER: LazyLock<Option<usize>> = LazyLock::new(|| env_bytes("III_BENCH_UDS_BUF"));

/// EXPERIMENT: overrides [`READ_BUFFER_BYTES`].
static READ_BUFFER: LazyLock<usize> =
    LazyLock::new(|| env_bytes("III_BENCH_SDK_READ_BUF").unwrap_or(READ_BUFFER_BYTES));

async fn open_socket(
    uri: &tokio_tungstenite::tungstenite::http::Uri,
) -> Result<EngineSocket, Error> {
    if let Some(path) = UDS_PATH.as_deref() {
        let socket = UnixStream::connect(path).await?;
        if let Some(bytes) = *UDS_BUFFER {
            let socket = socket2::SockRef::from(&socket);
            socket.set_send_buffer_size(bytes)?;
            socket.set_recv_buffer_size(bytes)?;
        }
        return Ok(EngineSocket::Unix(socket));
    }
    let host = uri.host().ok_or(Error::Url(UrlError::NoHostName))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = uri
        .port_u16()
        .or_else(|| match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or(Error::Url(UrlError::UnsupportedUrlScheme))?;
    Ok(EngineSocket::Tcp(TcpStream::connect((host, port)).await?))
}

/// A client WebSocket to the engine, over plain TCP, TLS or a Unix socket.
pub(crate) type WsStream = WebSocketStream<MaybeTlsStream<EngineSocket>>;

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
    let config = config.unwrap_or_default().read_buffer_size(*READ_BUFFER);
    let request = request.into_client_request()?;
    let socket = open_socket(request.uri()).await?;
    let (stream, response) =
        client_async_tls_with_config(request, socket, Some(config), None).await?;
    let tcp_nodelay = negotiate_nodelay(&stream, &response);
    tracing::debug!(tcp_nodelay, "connected to the engine");
    Ok((stream, response))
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
    let socket = match stream.get_ref() {
        MaybeTlsStream::Plain(socket) => socket,
        MaybeTlsStream::Rustls(tls) => tls.get_ref().0,
        _ => {
            tracing::debug!("unsupported TLS backend; keeping Nagle on");
            return false;
        }
    };
    let EngineSocket::Tcp(tcp) = socket else {
        return false;
    };
    match tcp.set_nodelay(true) {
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
        let MaybeTlsStream::Plain(super::EngineSocket::Tcp(tcp)) = stream.get_ref() else {
            panic!("expected a plain TCP connection");
        };
        tcp.nodelay().unwrap()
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
