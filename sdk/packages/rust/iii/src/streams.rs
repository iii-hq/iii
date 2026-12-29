//! Call-native streams: [`InputStream`] and [`OutputStream`] are values in
//! call payloads and results.
//!
//! A stream crosses a call as the ref of one end of an engine pipe
//! (`{ channel_id, access_key, direction }`, the JSON every SDK reads). The
//! SDK makes the pipe and moves the bytes:
//!
//! - What it sends (a call's payload, a handler's result) is walked for
//!   streams built here ([`InputStream::from_reader`], [`from_stream`],
//!   [`from_bytes`], [`OutputStream::to_writer`], or a received stream already
//!   read from or written to). Each gets a pipe from
//!   `engine::channels::create`, its ref takes the stream's place, and a task
//!   pumps the data: the source into the pipe, or the pipe into the sink. A
//!   received stream not yet used is sent as its own ref (forwarded): no byte
//!   passes through this worker.
//! - What it receives deserializes: a `read` ref is an [`InputStream`], a
//!   `write` ref an [`OutputStream`], in a handler's input and in a call's
//!   result alike. A captured `input` / `output` of an observed call arrives
//!   as a [`StreamInfo`].
//!
//! In-process (a call this worker dispatches to its own function) a stream
//! passes as is: the handler reads the caller's source, or writes into the
//! caller's sink, with no pipe.
//!
//! [`from_stream`]: InputStream::from_stream
//! [`from_bytes`]: InputStream::from_bytes

use std::{
    collections::{HashMap, HashSet},
    fmt, io,
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use schemars::{JsonSchema, r#gen::SchemaGenerator, schema::Schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{oneshot, watch};

use crate::{
    channels::{
        ChannelDirection, ChannelItem, Frame, FrameStream, MAX_FRAME_SIZE, StreamChannelRef,
        WriterEnd, abort_detached, channel_url, is_channel_ref, read_frames,
    },
    context,
    error::Error,
    iii::{IIIClient, MutexExt},
    payload::Payload,
    protocol::{Activation, CallRequest},
};

// =============================================================================
// Binding: which engine a ref-backed stream dials
// =============================================================================

/// Where a ref-backed stream opens its socket: the engine address and the
/// handshake headers of a client.
#[derive(Clone)]
struct Endpoint {
    address: String,
    headers: HashMap<String, String>,
}

impl Endpoint {
    fn of(iii: &IIIClient) -> Self {
        let (address, headers) = iii.stream_endpoint();
        Self { address, headers }
    }
}

const UNBOUND: &str = "the stream is not bound to a client: it was received outside a handler \
     while no single IIIClient is alive; call bind(&iii) before reading or writing it";

/// The endpoint of `bound`, or else of the handler's client, or else of the
/// only client alive, which it is then bound to.
fn resolve_endpoint(bound: &Mutex<Option<Endpoint>>) -> Result<Endpoint, Error> {
    if let Some(endpoint) = bound.lock_or_recover().clone() {
        return Ok(endpoint);
    }
    let client = context::handler_client()
        .or_else(IIIClient::only_live)
        .ok_or_else(|| Error::Runtime(UNBOUND.to_string()))?;
    let endpoint = Endpoint::of(&client);
    *bound.lock_or_recover() = Some(endpoint.clone());
    Ok(endpoint)
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// The reader id of a stream sent on: every later read fails.
const SENT: u64 = u64::MAX;

// =============================================================================
// Placeholders: locally built streams until a call or result carries them
// =============================================================================

/// The `channel_id` prefix of a placeholder ref.
const PLACEHOLDER_PREFIX: &str = "local:";

/// A placeholder not claimed within this long is dropped.
const PLACEHOLDER_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
enum Local {
    Input(Arc<InputInner>),
    Output(Arc<OutputInner>),
}

/// The streams serialized as placeholders, by token. A call or result that
/// carries one claims it (a pipe replaces it); a handler or caller in this
/// process that deserializes one takes the stream itself.
static PLACEHOLDERS: LazyLock<Mutex<HashMap<String, (Instant, Local)>>> =
    LazyLock::new(Default::default);

/// Whether a result may hold a stream that this process made or received:
/// until then it is sent as the handler wrote it, without a look inside.
pub(crate) fn in_use() -> bool {
    placeholders_used() || RECEIVED_LEN.load(Ordering::Acquire) != 0
}

/// Set once a placeholder was made: until then no value needs a walk.
static PLACEHOLDERS_USED: AtomicBool = AtomicBool::new(false);

fn placeholders_used() -> bool {
    PLACEHOLDERS_USED.load(Ordering::Acquire)
}

fn register(token: &str, entry: Local) {
    let now = Instant::now();
    let expired: Vec<(Instant, Local)> = {
        let mut map = PLACEHOLDERS.lock_or_recover();
        let stale: Vec<String> = map
            .iter()
            .filter(|(_, (at, _))| now.duration_since(*at) >= PLACEHOLDER_TTL)
            .map(|(token, _)| token.clone())
            .collect();
        let expired = stale.iter().filter_map(|t| map.remove(t)).collect();
        map.insert(token.to_string(), (now, entry));
        expired
    };
    PLACEHOLDERS_USED.store(true, Ordering::Release);
    // Dropped outside the lock: a stream's drop may abort its socket.
    drop(expired);
}

fn claim(token: &str) -> Option<Local> {
    let claimed = PLACEHOLDERS.lock_or_recover().remove(token);
    claimed.map(|(_, entry)| entry)
}

fn peek(token: &str) -> Option<Local> {
    PLACEHOLDERS
        .lock_or_recover()
        .get(token)
        .map(|(_, entry)| entry.clone())
}

/// The token and direction of a placeholder ref.
fn placeholder_of(value: &Value) -> Option<(&str, ChannelDirection)> {
    let obj = value.as_object()?;
    let token = obj
        .get("channel_id")?
        .as_str()?
        .strip_prefix(PLACEHOLDER_PREFIX)?;
    if !obj.get("access_key")?.as_str()?.is_empty() {
        return None;
    }
    let direction = match obj.get("direction")?.as_str()? {
        "read" => ChannelDirection::Read,
        "write" => ChannelDirection::Write,
        _ => return None,
    };
    Some((token, direction))
}

fn serialize_placeholder<S: Serializer>(
    serializer: S,
    token: &str,
    direction: ChannelDirection,
) -> Result<S::Ok, S::Error> {
    StreamChannelRef {
        channel_id: format!("{PLACEHOLDER_PREFIX}{token}"),
        access_key: String::new(),
        direction,
    }
    .serialize(serializer)
}

fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// What a stream serializes to.
enum Wire {
    /// Its own ref: forwarded.
    Ref(StreamChannelRef),
    /// A placeholder the outbound walk replaces.
    Placeholder(String),
}

/// The ref fields of a stream value; extra keys are tolerated.
#[derive(Deserialize)]
struct WireRef {
    channel_id: String,
    access_key: String,
    direction: ChannelDirection,
}

impl WireRef {
    fn placeholder_token(&self) -> Option<&str> {
        self.channel_id
            .strip_prefix(PLACEHOLDER_PREFIX)
            .filter(|_| self.access_key.is_empty())
    }

    fn into_ref(self) -> StreamChannelRef {
        StreamChannelRef {
            channel_id: self.channel_id,
            access_key: self.access_key,
            direction: self.direction,
        }
    }

    /// The key a received stream of this ref is tracked under.
    fn key(&self) -> RefKey {
        (
            self.channel_id.clone(),
            self.access_key.clone(),
            self.direction,
        )
    }
}

impl From<StreamChannelRef> for WireRef {
    fn from(channel: StreamChannelRef) -> Self {
        Self {
            channel_id: channel.channel_id,
            access_key: channel.access_key,
            direction: channel.direction,
        }
    }
}

fn gone(channel_id: &str) -> String {
    format!(
        "stream {channel_id} is no longer available: it was already received or sent, or not \
         claimed within 5 minutes"
    )
}

// =============================================================================
// InputStream
// =============================================================================

#[derive(Clone)]
enum ReadStatus {
    /// Nothing read yet.
    Unread,
    /// A reader started.
    Reading,
    /// The writer closed it and everything was read.
    Ended,
    /// It ended with this error (an abort, a failed dial).
    Failed(Error),
    /// Cancelled by its reader, or by the handler guard: every later read
    /// fails with [`Error::StreamClosed`] and this reason, never ends.
    Cancelled(&'static str),
    /// Its own ref was sent on: the other side reads it.
    Forwarded,
    /// A pump took the rest of it, to send it on through a pipe.
    Piped,
}

struct ReadState {
    status: ReadStatus,
    /// The frames still to read: a local source from the start, the socket
    /// of a ref-backed stream from its first read.
    frames: Option<FrameStream>,
    /// The reader that owns the stream (one reader, R6); 0 before any.
    reader: u64,
    /// The rest of a binary frame an `AsyncRead` buffer could not take.
    leftover: Option<Bytes>,
    /// The waker of a read in flight, woken by a cancel.
    waker: Option<Waker>,
    /// The failure was already returned to the reader.
    failure_seen: bool,
    /// The invocation guard that settles it (0 for none, `SENT` while a
    /// placeholder carries it to an in-process receiver).
    holder: u64,
    /// What took the rest of it (an in-process receiver, or the reader of a
    /// pump), while that is alive: an abort of this one reaches it.
    next: Weak<InputInner>,
}

pub(crate) struct InputInner {
    /// The pipe end it reads, for a stream received or made with a pipe.
    channel: Option<StreamChannelRef>,
    bound: Mutex<Option<Endpoint>>,
    state: Mutex<ReadState>,
    token: OnceLock<String>,
}

impl InputInner {
    fn new(channel: Option<StreamChannelRef>, frames: Option<FrameStream>) -> Self {
        Self {
            channel,
            bound: Mutex::new(None),
            state: Mutex::new(ReadState {
                status: ReadStatus::Unread,
                frames,
                reader: 0,
                leftover: None,
                waker: None,
                failure_seen: false,
                holder: 0,
                next: Weak::new(),
            }),
            token: OnceLock::new(),
        }
    }

    fn token(&self) -> &str {
        self.token.get_or_init(new_token)
    }

    fn open_frames(&self) -> Result<FrameStream, Error> {
        match &self.channel {
            Some(channel) => {
                let endpoint = resolve_endpoint(&self.bound)?;
                Ok(read_frames(
                    channel_url(&endpoint.address, channel),
                    endpoint.headers,
                ))
            }
            None => Ok(Box::pin(futures_util::stream::empty())),
        }
    }

    /// The next frame for `reader`. A second reader gets an error (R6).
    fn poll_frame(&self, cx: &mut Context<'_>, reader: u64) -> Poll<Option<Result<Frame, Error>>> {
        self.poll_frame_upto(cx, reader, usize::MAX)
    }

    /// The next frame for `reader`, a binary one cut to `limit` bytes: the
    /// rest is kept for the next read under the same lock, so a hand-off
    /// cannot take the stream between the two and lose it.
    fn poll_frame_upto(
        &self,
        cx: &mut Context<'_>,
        reader: u64,
        limit: usize,
    ) -> Poll<Option<Result<Frame, Error>>> {
        let mut st = self.state.lock_or_recover();
        match self.poll_locked(&mut st, cx, reader) {
            Poll::Ready(Some(Ok(Frame::Binary(mut data)))) if data.len() > limit => {
                st.leftover = Some(data.split_off(limit));
                Poll::Ready(Some(Ok(Frame::Binary(data))))
            }
            polled => polled,
        }
    }

    fn poll_locked(
        &self,
        st: &mut ReadState,
        cx: &mut Context<'_>,
        reader: u64,
    ) -> Poll<Option<Result<Frame, Error>>> {
        // A cancel is never the end of the stream: what was read is not all
        // of it, so every read from then on fails.
        if let ReadStatus::Cancelled(reason) = &st.status {
            return Poll::Ready(Some(Err(Error::StreamClosed((*reason).to_string()))));
        }
        if st.reader == 0 {
            st.reader = reader;
        } else if st.reader != reader {
            return Poll::Ready(Some(Err(already_read())));
        }
        match &st.status {
            ReadStatus::Unread | ReadStatus::Reading => {}
            ReadStatus::Ended => return Poll::Ready(None),
            ReadStatus::Cancelled(reason) => {
                return Poll::Ready(Some(Err(Error::StreamClosed((*reason).to_string()))));
            }
            ReadStatus::Forwarded | ReadStatus::Piped => {
                return Poll::Ready(Some(Err(already_read())));
            }
            ReadStatus::Failed(error) => {
                if st.failure_seen {
                    return Poll::Ready(None);
                }
                let error = error.clone();
                st.failure_seen = true;
                return Poll::Ready(Some(Err(error)));
            }
        }
        st.status = ReadStatus::Reading;
        if let Some(rest) = st.leftover.take() {
            return Poll::Ready(Some(Ok(Frame::Binary(rest))));
        }
        if st.frames.is_none() {
            match self.open_frames() {
                Ok(frames) => st.frames = Some(frames),
                Err(error) => {
                    st.status = ReadStatus::Failed(error.clone());
                    st.failure_seen = true;
                    return Poll::Ready(Some(Err(error)));
                }
            }
        }
        let frames = st.frames.as_mut().expect("opened above");
        match frames.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(error))) => {
                st.frames = None;
                st.status = ReadStatus::Failed(error.clone());
                st.failure_seen = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                st.frames = None;
                st.status = ReadStatus::Ended;
                Poll::Ready(None)
            }
            Poll::Pending => {
                st.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    /// Stops reading: the socket, if open, is dropped, and a read in flight
    /// fails, as every later one does, with `reason`. A stream never read
    /// opens no socket. A stream that already ended stays as it is.
    fn cancel(&self, reason: &'static str) {
        self.stop(ReadStatus::Cancelled(reason));
    }

    /// Fails the stream for its reader with an abort: the source a call
    /// passed in-process, when the call ended before its handler read it all
    /// (as the pipe of a call through the engine aborts). One its handler
    /// passed on aborts what took the rest of it, as each pipe along routed
    /// calls would.
    fn abort(&self, reason: &str) {
        let failed = || {
            ReadStatus::Failed(Error::StreamAborted {
                reason: reason.to_string(),
            })
        };
        self.stop(failed());
        let mut next = self.state.lock_or_recover().next.upgrade();
        while let Some(inner) = next {
            inner.stop(failed());
            next = inner.state.lock_or_recover().next.upgrade();
        }
    }

    fn stop(&self, status: ReadStatus) {
        let (frames, waker) = {
            let mut st = self.state.lock_or_recover();
            if !matches!(st.status, ReadStatus::Unread | ReadStatus::Reading) {
                return;
            }
            st.status = status;
            st.leftover = None;
            st.failure_seen = false;
            (st.frames.take(), st.waker.take())
        };
        drop(frames);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Hands the stream to the in-process receiver of a call: a new inner
    /// takes what is left of it (its first reader reads the rest), and this
    /// one counts as sent, so sending or reading it here again fails with
    /// `STREAM_IN_USE`, as for a stream a call pumped into a pipe. `None` for
    /// a stream that is not readable any more: the receiver gets it as is,
    /// and its reads fail as they would here.
    fn hand_off(&self) -> Option<Arc<InputInner>> {
        let (moved, waker) = {
            let mut st = self.state.lock_or_recover();
            if !matches!(st.status, ReadStatus::Unread | ReadStatus::Reading) {
                return None;
            }
            let moved = self.move_rest(&mut st);
            // Its receiver's guard takes it once the handler holds it.
            moved.state.lock_or_recover().holder = SENT;
            (moved, st.waker.take())
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Some(moved)
    }

    /// Moves what is left of the stream (`st` is its state) to a new inner,
    /// which an abort of this one reaches; this one counts as sent.
    fn move_rest(&self, st: &mut ReadState) -> Arc<InputInner> {
        let moved = InputInner::new(self.channel.clone(), st.frames.take());
        {
            let mut next = moved.state.lock_or_recover();
            next.status = st.status.clone();
            next.leftover = st.leftover.take();
        }
        *moved.bound.lock_or_recover() = self.bound.lock_or_recover().clone();
        let moved = Arc::new(moved);
        st.status = ReadStatus::Piped;
        st.reader = SENT;
        st.next = Arc::downgrade(&moved);
        moved
    }

    /// R3: cancels a stream the handler started reading and did not finish.
    /// Sent in-process after a read began: its receiver's first reader
    /// reads the rest.
    fn hand_over(&self) {
        let mut st = self.state.lock_or_recover();
        if matches!(st.status, ReadStatus::Reading) {
            st.reader = 0;
        }
    }

    /// R3, by the guard `holder`: cancelled if it started reading it. One
    /// it sent in-process is its receiver's to settle.
    fn settle(&self, holder: u64) {
        let reading = {
            let st = self.state.lock_or_recover();
            matches!(st.status, ReadStatus::Reading) && st.holder == holder
        };
        if reading {
            self.cancel(CANCELLED_BY_GUARD);
        }
    }

    fn wire(&self) -> Wire {
        let mut st = self.state.lock_or_recover();
        match (&self.channel, &st.status) {
            (Some(channel), ReadStatus::Unread) => {
                st.status = ReadStatus::Forwarded;
                st.reader = SENT;
                Wire::Ref(channel.clone())
            }
            // Anything else, a stream already sent included, is the walk's
            // to pump or to refuse, or an in-process receiver's.
            _ => {
                st.holder = SENT;
                Wire::Placeholder(self.token().to_string())
            }
        }
    }

    /// The rest of the stream, for a pump that sends it on (R5). The pump
    /// reads it through an inner of its own, so an abort of this one (the
    /// in-process call that passed it failed) reaches the pump.
    fn take_source(&self) -> Result<FrameStream, Error> {
        let (moved, waker) = {
            let mut st = self.state.lock_or_recover();
            match &st.status {
                ReadStatus::Unread | ReadStatus::Reading => {}
                ReadStatus::Ended => return Err(read_to_the_end()),
                ReadStatus::Failed(error) => return Err(error.clone()),
                ReadStatus::Cancelled(reason) => {
                    return Err(Error::StreamClosed((*reason).to_string()));
                }
                ReadStatus::Forwarded | ReadStatus::Piped => return Err(already_sent()),
            }
            if st.frames.is_none() {
                st.frames = Some(self.open_frames()?);
            }
            (self.move_rest(&mut st), st.waker.take())
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(Box::pin(Frames {
            inner: moved,
            reader: next_id(),
            done: false,
        }))
    }

    /// Why sending it fails, checked before anything is sent: read to the
    /// end or already sent (`STREAM_IN_USE`), or cancelled (`STREAM_CLOSED`).
    fn refusal(&self) -> Option<Error> {
        match &self.state.lock_or_recover().status {
            ReadStatus::Ended => Some(read_to_the_end()),
            ReadStatus::Forwarded | ReadStatus::Piped => Some(already_sent()),
            ReadStatus::Cancelled(reason) => Some(Error::StreamClosed((*reason).to_string())),
            ReadStatus::Unread | ReadStatus::Reading | ReadStatus::Failed(_) => None,
        }
    }

    fn describe(&self) -> &'static str {
        match self.state.lock_or_recover().status {
            ReadStatus::Unread => "unread",
            ReadStatus::Reading => "reading",
            ReadStatus::Ended => "ended",
            ReadStatus::Failed(_) => "failed",
            ReadStatus::Cancelled(_) => "cancelled",
            ReadStatus::Forwarded => "forwarded",
            ReadStatus::Piped => "piped",
        }
    }
}

/// Why a read of a stream its reader cancelled fails.
const CANCELLED: &str = "the stream was cancelled";

/// Why a read of a stream the handler guard cancelled fails (R3).
const CANCELLED_BY_GUARD: &str =
    "the stream was cancelled when its handler returned: read it before returning";

fn read_to_the_end() -> Error {
    Error::StreamInUse(
        "the stream was already read to the end: there is nothing left to send".into(),
    )
}

fn already_read() -> Error {
    Error::StreamInUse(
        "the stream already has a reader: an InputStream is read once, by one reader (a clone \
         is another reader), and not after it was sent on"
            .into(),
    )
}

fn already_sent() -> Error {
    Error::StreamInUse("the stream was already sent: a stream can be sent once".into())
}

fn sent_twice() -> Error {
    Error::StreamInUse("a stream can be sent once: the same stream appears twice".into())
}

/// The read side of a stream: bytes (and messages) a function receives.
///
/// An `InputStream` arrives as a field of a handler's input or of a call's
/// result (a `read` ref deserializes to it), or is built to be sent:
/// [`from_reader`](Self::from_reader), [`from_stream`](Self::from_stream),
/// [`from_bytes`](Self::from_bytes). Put it in a call payload or a handler
/// result and the SDK streams it to the other side. A read ref found in a
/// raw value opens with [`from_ref`](Self::from_ref).
///
/// Read it once, one way: as a `Stream` of byte chunks, an `AsyncRead`,
/// [`read_all`](Self::read_all), [`text`](Self::text),
/// [`lines`](Self::lines), [`messages`](Self::messages) (text frames, JSON
/// decoded) or [`frames`](Self::frames) (both, in order). Byte reads skip
/// text frames. A second reader gets [`Error::StreamInUse`]. The socket opens
/// on the first read.
///
/// An abort (its writer failed or called
/// [`OutputStream::abort`](crate::OutputStream::abort)) ends a read with
/// [`Error::StreamAborted`], after the data sent before it.
///
/// In a handler, a stream the handler started reading and did not finish is
/// cancelled when the handler returns; one never read is left alone. One sent
/// on unread (in a call payload or the result) is forwarded: its ref goes, no
/// byte passes through this worker. One sent on after reading is pumped from
/// where it is. A stream is sent once: sending it twice, or after it was read
/// to the end, fails with [`Error::StreamInUse`].
///
/// A received stream binds to the client of the handler it was received in,
/// or else to the only [`IIIClient`] alive; with several, call
/// [`bind`](Self::bind). A clone is a handle to the same stream, and another
/// reader: only one of them can read it.
pub struct InputStream {
    inner: Arc<InputInner>,
    /// This handle's reader id, for its `Stream` and `AsyncRead` reads.
    reader: u64,
}

impl Clone for InputStream {
    fn clone(&self) -> Self {
        Self::from_arc(self.inner.clone())
    }
}

impl InputStream {
    fn from_arc(inner: Arc<InputInner>) -> Self {
        Self {
            inner,
            reader: next_id(),
        }
    }

    fn from_inner(inner: InputInner) -> Self {
        Self::from_arc(Arc::new(inner))
    }

    /// A new stream on the pipe end `channel`, bound to `iii`.
    pub(crate) fn from_channel(channel: StreamChannelRef, iii: &IIIClient) -> Self {
        let stream = Self::from_inner(InputInner::new(Some(channel), None));
        stream.bind(iii);
        stream
    }

    /// Opens a read ref (one `extract_channel_refs` found in a call's
    /// result read as a [`Value`], say) as a stream bound to `iii`. It is
    /// what deserializing the ref into an `InputStream` gives: a received
    /// stream its invocation tracks is that stream, a stream of this process
    /// passed as a placeholder is that stream, and in a handler the guard
    /// settles it. A `write` ref, or a placeholder already received, fails
    /// with [`Error::Runtime`].
    ///
    /// ```rust,no_run
    /// # use iii_sdk::{CallRequest, IIIClient, InputStream};
    /// # use iii_sdk::protocol::{ChannelDirection, extract_channel_refs};
    /// # use serde_json::json;
    /// # async fn demo(iii: &IIIClient) -> Result<(), iii_sdk::Error> {
    /// let result = iii
    ///     .call(CallRequest::new("reports::export", json!({ "report_id": "r-42" })))
    ///     .await?;
    /// for (path, channel) in extract_channel_refs(&result) {
    ///     if channel.direction == ChannelDirection::Read {
    ///         let body = InputStream::from_ref(channel, iii)?;
    ///         println!("{path}: {}", body.text().await?);
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    pub fn from_ref(channel: StreamChannelRef, iii: &IIIClient) -> Result<InputStream, Error> {
        let stream = Self::received(WireRef::from(channel)).map_err(Error::Runtime)?;
        stream.bind(iii);
        Ok(stream)
    }

    /// The stream a received read ref stands for (see [`from_ref`]): its
    /// placeholder's stream, the one its invocation tracks, or a new one;
    /// bound to the handler's client and tracked by its guard.
    ///
    /// [`from_ref`]: Self::from_ref
    fn received(wire: WireRef) -> Result<Self, String> {
        if wire.direction != ChannelDirection::Read {
            return Err(
                "expected a stream to read (direction \"read\"): a \"write\" ref is an OutputStream"
                    .into(),
            );
        }
        let stream = match wire.placeholder_token() {
            Some(token) => match claim(token) {
                Some(Local::Input(inner)) => {
                    inner.hand_over();
                    InputStream::from_arc(inner)
                }
                Some(other) => {
                    register(token, other);
                    return Err(gone(&wire.channel_id));
                }
                None => return Err(gone(&wire.channel_id)),
            },
            None => {
                // A ref the invocation received: the handler's stream, typed
                // or read from its raw input.
                let key = wire.key();
                if let Some(Tracked::Input(inner)) = received_stream(&key) {
                    return Ok(InputStream::from_arc(inner));
                }
                InputStream::from_inner(InputInner::new(Some(wire.into_ref()), None))
            }
        };
        if let Some(client) = context::handler_client() {
            let mut bound = stream.inner.bound.lock_or_recover();
            if bound.is_none() {
                *bound = Some(Endpoint::of(&client));
            }
        }
        if let Some(guard) = context::current_streams() {
            guard.track(Tracked::Input(stream.inner.clone()));
        }
        Ok(stream)
    }

    fn from_frames(frames: FrameStream) -> Self {
        Self::from_inner(InputInner::new(None, Some(frames)))
    }

    /// A stream of what `reader` yields, read in chunks of up to 64 KiB. A
    /// read error aborts the stream with its message.
    ///
    /// ```rust,no_run
    /// # use iii_sdk::{CallRequest, IIIClient, InputStream};
    /// # use serde_json::json;
    /// # async fn demo(iii: &IIIClient) -> Result<(), Box<dyn std::error::Error>> {
    /// let result = iii
    ///     .call(CallRequest::new("files::process", json!({
    ///         "filename": "report.csv",
    ///         "body": InputStream::from_reader(tokio::fs::File::open("report.csv").await?),
    ///     })))
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn from_reader<R>(reader: R) -> Self
    where
        R: AsyncRead + Send + 'static,
    {
        let frames = futures_util::stream::unfold(Some(Box::pin(reader)), |reader| async move {
            let mut reader = reader?;
            let mut buf = vec![0u8; MAX_FRAME_SIZE];
            match reader.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((Ok(Frame::Binary(Bytes::from(buf))), Some(reader)))
                }
                Err(error) => Some((
                    Err(Error::StreamAborted {
                        reason: error.to_string(),
                    }),
                    None,
                )),
            }
        });
        Self::from_frames(Box::pin(frames))
    }

    /// A stream of the chunks `stream` yields. An `Err` aborts the stream
    /// with its message: the reader gets [`Error::StreamAborted`], not a
    /// short stream that looks complete.
    pub fn from_stream<S, B, E>(stream: S) -> Self
    where
        S: Stream<Item = Result<B, E>> + Send + 'static,
        B: Into<Bytes>,
        E: fmt::Display,
    {
        let frames = stream.map(|item| match item {
            Ok(chunk) => Ok(Frame::Binary(chunk.into())),
            Err(error) => Err(Error::StreamAborted {
                reason: error.to_string(),
            }),
        });
        Self::from_frames(Box::pin(frames))
    }

    /// A stream of `bytes`.
    pub fn from_bytes(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        let frames: FrameStream = if bytes.is_empty() {
            Box::pin(futures_util::stream::empty())
        } else {
            Box::pin(futures_util::stream::once(async move {
                Ok(Frame::Binary(bytes))
            }))
        };
        Self::from_frames(frames)
    }

    /// Binds a received stream to `iii`: its socket opens on that client's
    /// engine, with its handshake headers. Needed only outside a handler
    /// while several clients are alive.
    pub fn bind(&self, iii: &IIIClient) -> &Self {
        *self.inner.bound.lock_or_recover() = Some(Endpoint::of(iii));
        self
    }

    fn frames_for(&self, reader: u64) -> Frames {
        Frames {
            inner: self.inner.clone(),
            reader,
            done: false,
        }
    }

    fn reader(&self) -> Frames {
        self.frames_for(next_id())
    }

    /// Reads the whole stream (its binary frames).
    pub async fn read_all(&self) -> Result<Vec<u8>, Error> {
        let mut frames = self.reader();
        let mut buffer = Vec::new();
        while let Some(frame) = frames.next().await {
            if let Frame::Binary(data) = frame? {
                buffer.extend_from_slice(&data);
            }
        }
        Ok(buffer)
    }

    /// Reads the whole stream as UTF-8 text; invalid sequences become
    /// U+FFFD.
    pub async fn text(&self) -> Result<String, Error> {
        let bytes = self.read_all().await?;
        Ok(match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        })
    }

    /// The stream's lines, without their `\n` (or `\r\n`); the last one may
    /// have no newline. Invalid UTF-8 becomes U+FFFD. The stream is `Unpin`,
    /// so `next()` and `try_next()` work on it without pinning.
    pub fn lines(&self) -> impl Stream<Item = Result<String, Error>> + Send + Unpin + 'static {
        fn line(mut bytes: Vec<u8>) -> String {
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
            }
        }
        Box::pin(futures_util::stream::unfold(
            (self.reader(), Vec::<u8>::new(), false),
            |(mut frames, mut buf, mut ended)| async move {
                loop {
                    if let Some(newline) = buf.iter().position(|b| *b == b'\n') {
                        let mut taken: Vec<u8> = buf.drain(..=newline).collect();
                        taken.pop();
                        return Some((Ok(line(taken)), (frames, buf, ended)));
                    }
                    if ended {
                        if buf.is_empty() {
                            return None;
                        }
                        let last = String::from_utf8_lossy(&buf).into_owned();
                        return Some((Ok(last), (frames, Vec::new(), true)));
                    }
                    match frames.next().await {
                        Some(Ok(Frame::Binary(data))) => buf.extend_from_slice(&data),
                        Some(Ok(Frame::Text(_))) => {}
                        Some(Err(error)) => return Some((Err(error), (frames, Vec::new(), true))),
                        None => ended = true,
                    }
                }
            },
        ))
    }

    /// The stream's messages: its text frames, each decoded as JSON into
    /// `T`. A frame that is not JSON is decoded from the raw string (so a
    /// `T` of `String` or `Value` takes it). Binary frames are skipped. The
    /// stream is `Unpin`, so `next()` and `try_next()` work on it without
    /// pinning.
    pub fn messages<T>(&self) -> impl Stream<Item = Result<T, Error>> + Send + Unpin + 'static
    where
        T: DeserializeOwned + Send + 'static,
    {
        Box::pin(self.reader().filter_map(|frame| async move {
            match frame {
                Ok(Frame::Binary(_)) => None,
                Ok(Frame::Text(text)) => Some(decode_message(text)),
                Err(error) => Some(Err(error)),
            }
        }))
    }

    /// Every frame, in order: text frames (messages) and binary frames
    /// (bytes). The stream is `Unpin`.
    pub fn frames(
        &self,
    ) -> impl Stream<Item = Result<ChannelItem, Error>> + Send + Unpin + 'static {
        self.reader().map(|frame| frame.map(ChannelItem::from))
    }

    /// Stops reading. The socket, if open, closes, and the engine then
    /// closes the writer, as it does when a reader leaves. A read in flight,
    /// and every later read, fails with [`Error::StreamClosed`]: what was
    /// read is not the whole stream. A stream read to its end stays ended.
    pub async fn cancel(&self) {
        self.inner.cancel(CANCELLED);
    }
}

fn decode_message<T: DeserializeOwned>(text: String) -> Result<T, Error> {
    match serde_json::from_str::<T>(&text) {
        Ok(value) => Ok(value),
        Err(error) if error.is_syntax() || error.is_eof() => {
            T::deserialize(Value::String(text)).map_err(|_| Error::Serde(error.to_string()))
        }
        Err(error) => Err(Error::Serde(error.to_string())),
    }
}

/// The frames of one reader of a stream; ends after an error.
struct Frames {
    inner: Arc<InputInner>,
    reader: u64,
    done: bool,
}

impl Stream for Frames {
    type Item = Result<Frame, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        let polled = self.inner.poll_frame(cx, self.reader);
        if matches!(polled, Poll::Ready(None) | Poll::Ready(Some(Err(_)))) {
            self.done = true;
        }
        polled
    }
}

/// The byte chunks of the stream (its binary frames).
impl Stream for InputStream {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.inner.poll_frame(cx, self.reader) {
                Poll::Ready(Some(Ok(Frame::Binary(data)))) => return Poll::Ready(Some(Ok(data))),
                Poll::Ready(Some(Ok(Frame::Text(_)))) => continue,
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// The stream's bytes (its binary frames); an abort is an
/// [`io::Error`] wrapping [`Error::StreamAborted`].
impl AsyncRead for InputStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            match self.inner.poll_frame_upto(cx, self.reader, buf.remaining()) {
                Poll::Ready(Some(Ok(Frame::Binary(data)))) => {
                    if data.is_empty() {
                        continue;
                    }
                    buf.put_slice(&data);
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(Frame::Text(_)))) => continue,
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(io::Error::other(error))),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl fmt::Debug for InputStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputStream")
            .field(
                "channel_id",
                &self.inner.channel.as_ref().map(|c| c.channel_id.as_str()),
            )
            .field("state", &self.inner.describe())
            .finish()
    }
}

impl Serialize for InputStream {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.inner.wire() {
            Wire::Ref(channel) => channel.serialize(serializer),
            Wire::Placeholder(token) => {
                register(&token, Local::Input(self.inner.clone()));
                serialize_placeholder(serializer, &token, ChannelDirection::Read)
            }
        }
    }
}

impl<'de> Deserialize<'de> for InputStream {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let wire = WireRef::deserialize(deserializer)?;
        InputStream::received(wire).map_err(D::Error::custom)
    }
}

impl JsonSchema for InputStream {
    fn schema_name() -> String {
        "InputStream".to_string()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        stream_schema(
            "InputStream",
            ChannelDirection::Read,
            "A stream the function reads: the ref of the read end of an engine pipe \
             ({channel_id, access_key, direction: \"read\"}). The SDK opens it on first read.",
        )
    }
}

fn stream_schema(title: &str, direction: ChannelDirection, description: &str) -> Schema {
    use schemars::schema::{InstanceType, Metadata, ObjectValidation, SchemaObject};
    let string = |value: Option<&str>| {
        Schema::Object(SchemaObject {
            instance_type: Some(InstanceType::String.into()),
            const_value: value.map(|v| Value::String(v.to_string())),
            ..Default::default()
        })
    };
    let mut object = ObjectValidation::default();
    object
        .properties
        .insert("channel_id".to_string(), string(None));
    object
        .properties
        .insert("access_key".to_string(), string(None));
    object
        .properties
        .insert("direction".to_string(), string(Some(direction.as_str())));
    for key in ["channel_id", "access_key", "direction"] {
        object.required.insert(key.to_string());
    }
    let mut schema = SchemaObject {
        metadata: Some(Box::new(Metadata {
            title: Some(title.to_string()),
            description: Some(description.to_string()),
            ..Default::default()
        })),
        instance_type: Some(InstanceType::Object.into()),
        object: Some(Box::new(object)),
        ..Default::default()
    };
    schema
        .extensions
        .insert("x-iii-stream".to_string(), json!(direction.as_str()));
    Schema::Object(schema)
}

// =============================================================================
// OutputStream
// =============================================================================

/// How an output stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Closed,
    Aborted(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    /// Not written, sent to, or bridged yet.
    Unused,
    /// Written, sent to, or bridged.
    Used,
    /// Its own ref was sent on: the other side writes it.
    Forwarded,
    /// A pump writes into it what another function writes into a pipe.
    Piped,
}

struct OutState {
    usage: Use,
    outcome: Option<Outcome>,
}

enum OutIo {
    /// The write end of a pipe: dialed on first use.
    Ws(Option<WriterEnd>),
    /// A local sink, until closed or aborted.
    Local(Option<Pin<Box<dyn AsyncWrite + Send>>>),
    /// The in-process receiver's handle on a stream of this process: what
    /// it does goes to that stream, and it ends on its own (dropped unfinished,
    /// it aborts that stream, as a dropped pipe writer would).
    Bridge(Arc<OutputInner>),
}

pub(crate) struct OutputInner {
    channel: Option<StreamChannelRef>,
    bound: Mutex<Option<Endpoint>>,
    io: tokio::sync::Mutex<OutIo>,
    state: Mutex<OutState>,
    kept_open: AtomicBool,
    /// Its in-process receiver dropped its handle without using it.
    released: AtomicBool,
    done: watch::Sender<Option<Outcome>>,
    token: OnceLock<String>,
    /// Why its local sink failed (a write or the shutdown): the stream was
    /// aborted with it, and the call that passed the sink fails with it.
    sink_failure: OnceLock<String>,
}

// An unused pipe may still need a WebSocket handshake just to send its abort.
// Cleanup gets a short, separate budget even if the call deadline has passed.
const PIPE_ABORT_TIMEOUT: Duration = Duration::from_secs(1);

fn closed() -> Error {
    Error::StreamClosed("the stream is closed: it was closed or aborted".into())
}

/// The error a call fails with when the sink it passed failed.
fn sink_failed(reason: &str) -> Error {
    Error::StreamAborted {
        reason: reason.to_string(),
    }
}

impl OutputInner {
    fn new(channel: Option<StreamChannelRef>, io: OutIo) -> Self {
        Self {
            channel,
            bound: Mutex::new(None),
            io: tokio::sync::Mutex::new(io),
            state: Mutex::new(OutState {
                usage: Use::Unused,
                outcome: None,
            }),
            kept_open: AtomicBool::new(false),
            released: AtomicBool::new(false),
            done: watch::Sender::new(None),
            token: OnceLock::new(),
            sink_failure: OnceLock::new(),
        }
    }

    /// Its local sink failed: the stream aborts with the sink's error, and
    /// the sink is dropped. Returns the error a pump into it fails with.
    fn fail_sink(&self, io: &mut OutIo, error: io::Error) -> Error {
        *io = OutIo::Local(None);
        let reason = self
            .sink_failure
            .get_or_init(|| format!("the sink failed: {error}"))
            .clone();
        if self.outcome().is_none() {
            self.finish(Outcome::Aborted(reason.clone()));
        }
        sink_failed(&reason)
    }

    /// The error the in-process receiver's write into this stream gets: a
    /// write into a sink that failed is a write after its reader left.
    fn bridged(&self, error: Error) -> Error {
        match self.sink_failure.get() {
            Some(reason) => Error::StreamClosed(format!("the stream is closed: {reason}")),
            None => error,
        }
    }

    /// The in-process receiver's handle on `target`.
    fn bridge(target: Arc<OutputInner>) -> Self {
        Self::new(None, OutIo::Bridge(target))
    }

    fn token(&self) -> &str {
        self.token.get_or_init(new_token)
    }

    /// Marks a write: fails on a stream that ended or was sent on.
    fn begin(&self) -> Result<(), Error> {
        let mut st = self.state.lock_or_recover();
        if st.outcome.is_some() {
            return Err(closed());
        }
        match st.usage {
            Use::Forwarded => Err(Error::StreamInUse(
                "the stream was sent to another function, which writes it".into(),
            )),
            Use::Unused => {
                st.usage = Use::Used;
                Ok(())
            }
            Use::Used | Use::Piped => Ok(()),
        }
    }

    fn writer_end<'a>(&self, slot: &'a mut Option<WriterEnd>) -> Result<&'a mut WriterEnd, Error> {
        if slot.is_none() {
            let channel = self.channel.as_ref().ok_or_else(closed)?;
            let endpoint = resolve_endpoint(&self.bound)?;
            *slot = Some(WriterEnd::new(
                channel_url(&endpoint.address, channel),
                endpoint.headers,
            ));
        }
        Ok(slot.as_mut().expect("set above"))
    }

    async fn write(&self, data: &[u8]) -> Result<(), Error> {
        let mut io = self.io.lock().await;
        self.begin()?;
        match &mut *io {
            OutIo::Ws(end) => self.writer_end(end)?.write(data).await,
            OutIo::Local(Some(sink)) => match sink.write_all(data).await {
                Ok(()) => Ok(()),
                Err(error) => Err(self.fail_sink(&mut io, error)),
            },
            OutIo::Local(None) => Err(closed()),
            OutIo::Bridge(target) => {
                let written = Box::pin(target.write(data)).await;
                written.map_err(|error| target.bridged(error))
            }
        }
    }

    async fn send_text(&self, text: &str) -> Result<(), Error> {
        let mut io = self.io.lock().await;
        self.begin()?;
        match &mut *io {
            OutIo::Ws(end) => self.writer_end(end)?.send_text(text).await,
            // A byte sink takes bytes only: messages are not written to it.
            OutIo::Local(_) => Ok(()),
            OutIo::Bridge(target) => {
                let sent = Box::pin(target.send_text(text)).await;
                sent.map_err(|error| target.bridged(error))
            }
        }
    }

    fn outcome(&self) -> Option<Outcome> {
        self.state.lock_or_recover().outcome.clone()
    }

    fn finish(&self, outcome: Outcome) {
        self.state.lock_or_recover().outcome = Some(outcome.clone());
        self.done.send_replace(Some(outcome));
    }

    fn forwarded(&self) -> bool {
        self.state.lock_or_recover().usage == Use::Forwarded
    }

    async fn close(&self) -> Result<(), Error> {
        let mut io = self.io.lock().await;
        if self.outcome().is_some() || self.forwarded() {
            return Ok(());
        }
        let result = match &mut *io {
            OutIo::Ws(end) => match self.writer_end(end) {
                Ok(end) => end.close().await,
                Err(error) => Err(error),
            },
            OutIo::Local(sink) => match sink.take() {
                Some(mut sink) => match sink.shutdown().await {
                    Ok(()) => Ok(()),
                    // Not closed: the sink may not hold the whole stream.
                    Err(error) => return Err(self.fail_sink(&mut io, error)),
                },
                None => Ok(()),
            },
            OutIo::Bridge(target) => {
                let closed = Box::pin(target.close()).await;
                closed.map_err(|error| target.bridged(error))
            }
        };
        self.finish(Outcome::Closed);
        result
    }

    async fn abort(&self, reason: &str) -> Result<(), Error> {
        let mut io = self.io.lock().await;
        if self.outcome().is_some() || self.forwarded() {
            return Ok(());
        }
        let result = match &mut *io {
            OutIo::Ws(slot) => {
                let result = match self.writer_end(slot) {
                    Ok(end) => tokio::time::timeout(PIPE_ABORT_TIMEOUT, end.abort(reason))
                        .await
                        .unwrap_or(Err(Error::Timeout)),
                    Err(error) => Err(error),
                };
                // A timed-out handshake or send must not keep the socket alive.
                slot.take();
                result
            }
            OutIo::Local(sink) => {
                sink.take();
                Ok(())
            }
            OutIo::Bridge(target) => Box::pin(target.abort(reason)).await,
        };
        self.finish(Outcome::Aborted(reason.to_string()));
        result
    }

    /// Aborts it from code that cannot wait (a `Drop`).
    fn abort_soon(self: &Arc<Self>, reason: &'static str) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let inner = self.clone();
            runtime.spawn(async move {
                let _ = inner.abort(reason).await;
            });
            return;
        }
        let mut st = self.state.lock_or_recover();
        if st.outcome.is_none() {
            st.outcome = Some(Outcome::Aborted(reason.into()));
            drop(st);
            self.done
                .send_replace(Some(Outcome::Aborted(reason.into())));
        }
    }

    /// Its in-process receiver dropped its handle without using it.
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.done.send_modify(|_| {});
    }

    /// Resolves once the stream closed or aborted.
    #[cfg(test)]
    async fn finished(&self) -> Outcome {
        loop {
            if let Some(outcome) = self.settled().await {
                return outcome;
            }
        }
    }

    /// Resolves once the stream closed or aborted (`Some`), or its
    /// in-process receiver dropped it unused (`None`).
    async fn settled(&self) -> Option<Outcome> {
        let mut done = self.done.subscribe();
        let ended = done
            .wait_for(|outcome| outcome.is_some() || self.released.load(Ordering::SeqCst))
            .await;
        match ended {
            Ok(outcome) => outcome.clone(),
            Err(_) => Some(Outcome::Aborted("dropped without close".into())),
        }
    }

    fn wire(&self) -> Wire {
        let mut st = self.state.lock_or_recover();
        match (&self.channel, st.usage, &st.outcome) {
            (Some(channel), Use::Unused, None) => {
                st.usage = Use::Forwarded;
                Wire::Ref(channel.clone())
            }
            // Anything else, a stream already sent included, is the walk's
            // to pump or to refuse.
            _ => Wire::Placeholder(self.token().to_string()),
        }
    }

    /// Takes the stream as the sink of a pump: one pump at a time, so a sink
    /// sent to one call is not filled by another as well.
    fn take_sink(&self) -> Result<(), Error> {
        let mut st = self.state.lock_or_recover();
        if st.outcome.is_some() {
            return Err(closed());
        }
        if matches!(st.usage, Use::Forwarded | Use::Piped) {
            return Err(already_sent());
        }
        st.usage = Use::Piped;
        Ok(())
    }

    /// Why sending it fails, checked before anything is sent: its ref was
    /// sent on, or a pump fills it (`STREAM_IN_USE`).
    fn refusal(&self) -> Option<Error> {
        match self.state.lock_or_recover().usage {
            Use::Forwarded | Use::Piped => Some(already_sent()),
            Use::Unused | Use::Used => None,
        }
    }

    /// Its ref was passed on as raw JSON: the other side writes it now.
    fn transfer(&self) {
        let mut st = self.state.lock_or_recover();
        if st.usage == Use::Unused && st.outcome.is_none() {
            st.usage = Use::Forwarded;
        }
    }

    /// R2: what the handler guard does with the stream once the handler
    /// returned `result`; `activation` when the invocation was an observer
    /// activation.
    fn settle(
        self: &Arc<Self>,
        result: &Result<Payload, Error>,
        activation: bool,
    ) -> Option<BoxFuture<'static, ()>> {
        if self.kept_open.load(Ordering::SeqCst) {
            return None;
        }
        let usage = {
            let st = self.state.lock_or_recover();
            if st.outcome.is_some() {
                return None;
            }
            st.usage
        };
        let abort = match (usage, result) {
            (Use::Used, Ok(_)) => None,
            (Use::Used, Err(error)) => Some(error.to_string()),
            // A plain call's untouched stream ends, so the caller's sink does.
            (Use::Unused, Ok(_)) if !activation => None,
            // Through an observer the event source decides: for the HTTP
            // worker, an untouched response with a value is a buffered
            // response, and closing it first would win its race.
            (Use::Unused, Ok(value)) if value.is_null() => None,
            // Untouched on failure: the caller learns from the error.
            _ => return None,
        };
        let inner = self.clone();
        Some(Box::pin(async move {
            let outcome = match abort {
                None => inner.close().await,
                Some(reason) => inner.abort(&reason).await,
            };
            if let Err(error) = outcome {
                tracing::debug!(error = %error, "stream not ended after its handler returned");
            }
        }))
    }

    fn describe(&self) -> String {
        let st = self.state.lock_or_recover();
        match &st.outcome {
            Some(Outcome::Closed) => "closed".to_string(),
            Some(Outcome::Aborted(reason)) => format!("aborted: {reason}"),
            None => format!("{:?}", st.usage).to_lowercase(),
        }
    }
}

impl Drop for OutputInner {
    fn drop(&mut self) {
        let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if st.outcome.is_some() {
            return;
        }
        let used = matches!(st.usage, Use::Used | Use::Piped);
        if !used {
            // An in-process receiver's handle dropped unused: the call that
            // passed the stream decides what that means.
            if st.usage == Use::Unused {
                if let OutIo::Bridge(target) = self.io.get_mut() {
                    target.release();
                }
            }
            return;
        }
        // Used and never ended: the reader must not take what it got for the
        // whole stream.
        const REASON: &str = "dropped without close";
        st.outcome = Some(Outcome::Aborted(REASON.into()));
        self.done
            .send_replace(Some(Outcome::Aborted(REASON.into())));
        match self.io.get_mut() {
            OutIo::Ws(Some(end)) => {
                if let Some(socket) = end.take_socket() {
                    abort_detached(socket, REASON);
                }
            }
            OutIo::Local(sink) => drop(sink.take()),
            OutIo::Bridge(target) => target.abort_soon(REASON),
            OutIo::Ws(None) => {}
        }
    }
}

type PendingWrite = Option<BoxFuture<'static, io::Result<usize>>>;
type PendingClose = Option<BoxFuture<'static, io::Result<()>>>;

/// The write side of a stream: where a function writes bytes and messages.
///
/// An `OutputStream` arrives as a field of a handler's input or of a call's
/// result (a `write` ref deserializes to it), or is built around a local sink
/// with [`to_writer`](Self::to_writer): put it in a call payload and the
/// function writes into the sink; the call resolves once the sink got the
/// whole stream (and fails with [`Error::StreamAborted`] if the writer
/// aborted it), within the call's timeout. A call whose result holds a stream
/// to write (the function returned a sink) resolves without waiting: the
/// caller writes it.
///
/// [`write`](Self::write) sends bytes (in binary frames of up to 64 KiB),
/// [`send`](Self::send) a message (a JSON text frame), and each resolves once
/// the chunk was taken. End it with [`close`](Self::close), or fail it with
/// [`abort`](Self::abort): the reader then gets an error, not a short stream.
/// A write after either fails with [`Error::StreamClosed`]. It is also an
/// `AsyncWrite`. A byte sink made with `to_writer` takes the
/// bytes only: messages are not written to it.
///
/// In a handler, the stream is ended when the handler returns: one it used is
/// closed when it succeeded and aborted when it failed. One it never used is
/// closed when it succeeded and left as is when it failed; in an observer
/// activation (an HTTP route target, say) it is closed only when the handler
/// returned `null` (`()`) and left as is with any other result, as the HTTP
/// worker reads an untouched response with a value as a buffered response.
/// Call [`keep_open`](Self::keep_open) to keep writing after the handler
/// returned. Dropped while used and not ended, it aborts.
pub struct OutputStream {
    inner: Arc<OutputInner>,
    pending: Mutex<(PendingWrite, PendingClose)>,
}

impl Clone for OutputStream {
    fn clone(&self) -> Self {
        Self::from_arc(self.inner.clone())
    }
}

impl OutputStream {
    fn from_arc(inner: Arc<OutputInner>) -> Self {
        Self {
            inner,
            pending: Mutex::new((None, None)),
        }
    }

    /// A new stream on the pipe end `channel`, bound to `iii`.
    pub(crate) fn from_channel(channel: StreamChannelRef, iii: &IIIClient) -> Self {
        let stream = Self::from_arc(Arc::new(OutputInner::new(Some(channel), OutIo::Ws(None))));
        stream.bind(iii);
        stream
    }

    /// A stream whose bytes go to `writer`: closing it flushes and shuts the
    /// writer down; an abort drops it as is.
    ///
    /// ```rust,no_run
    /// # use iii_sdk::{CallRequest, IIIClient, OutputStream};
    /// # use serde_json::json;
    /// # async fn demo(iii: &IIIClient) -> Result<(), Box<dyn std::error::Error>> {
    /// // Resolves once the file holds the whole PDF.
    /// iii.call(CallRequest::new("reports::render-pdf", json!({
    ///     "report_id": "r-42",
    ///     "out": OutputStream::to_writer(tokio::fs::File::create("r-42.pdf").await?),
    /// })))
    /// .await?;
    /// # Ok(()) }
    /// ```
    pub fn to_writer<W>(writer: W) -> Self
    where
        W: AsyncWrite + Send + 'static,
    {
        Self::from_arc(Arc::new(OutputInner::new(
            None,
            OutIo::Local(Some(Box::pin(writer))),
        )))
    }

    /// Binds a received stream to `iii`: its socket opens on that client's
    /// engine, with its handshake headers. Needed only outside a handler
    /// while several clients are alive.
    pub fn bind(&self, iii: &IIIClient) -> &Self {
        *self.inner.bound.lock_or_recover() = Some(Endpoint::of(iii));
        self
    }

    /// Writes `data`, in binary frames of up to 64 KiB. Resolves once taken.
    pub async fn write(&self, data: &[u8]) -> Result<(), Error> {
        self.inner.write(data).await
    }

    /// Sends `message` as a JSON text frame.
    pub async fn send<T: Serialize + ?Sized>(&self, message: &T) -> Result<(), Error> {
        let text = serde_json::to_string(message)?;
        self.inner.send_text(&text).await
    }

    /// Sends `text` as a text frame, as is.
    pub async fn send_text(&self, text: &str) -> Result<(), Error> {
        self.inner.send_text(text).await
    }

    /// Ends the stream: the reader reads to the end. A stream never written
    /// is opened and closed, so the reader sees an empty stream. Closing a
    /// stream already ended does nothing.
    pub async fn close(&self) -> Result<(), Error> {
        self.inner.close().await
    }

    /// Fails the stream with `reason`: the reader's read ends with
    /// [`Error::StreamAborted`] (through an engine pipe the reason is the
    /// engine's). A stream never written is opened first, so its reader
    /// always learns of it. Aborting a stream already ended does nothing.
    pub async fn abort(&self, reason: impl Into<String>) -> Result<(), Error> {
        self.inner.abort(&reason.into()).await
    }

    /// Keeps the stream open after the handler that received it returns: it
    /// is then this code's to close or abort.
    pub fn keep_open(&self) -> &Self {
        self.inner.kept_open.store(true, Ordering::SeqCst);
        self
    }
}

impl AsyncWrite for OutputStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let (write, _) = this.pending.get_mut().unwrap_or_else(|e| e.into_inner());
        if write.is_none() {
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            let n = buf.len().min(MAX_FRAME_SIZE);
            let chunk = buf[..n].to_vec();
            let inner = this.inner.clone();
            *write = Some(Box::pin(async move {
                inner
                    .write(&chunk)
                    .await
                    .map(|()| n)
                    .map_err(io::Error::other)
            }));
        }
        let polled = write.as_mut().expect("set above").as_mut().poll(cx);
        if polled.is_ready() {
            *write = None;
        }
        polled
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let (write, _) = this.pending.get_mut().unwrap_or_else(|e| e.into_inner());
        match write.as_mut() {
            None => Poll::Ready(Ok(())),
            Some(pending) => {
                let polled = pending.as_mut().poll(cx);
                if polled.is_ready() {
                    *write = None;
                }
                polled.map(|written| written.map(|_| ()))
            }
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Poll::Ready(Err(error)) = self.as_mut().poll_flush(cx) {
            return Poll::Ready(Err(error));
        }
        let this = self.get_mut();
        let (write, close) = this.pending.get_mut().unwrap_or_else(|e| e.into_inner());
        if write.is_some() {
            return Poll::Pending;
        }
        if close.is_none() {
            let inner = this.inner.clone();
            *close = Some(Box::pin(async move {
                inner.close().await.map_err(io::Error::other)
            }));
        }
        let polled = close.as_mut().expect("set above").as_mut().poll(cx);
        if polled.is_ready() {
            *close = None;
        }
        polled
    }
}

impl fmt::Debug for OutputStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputStream")
            .field(
                "channel_id",
                &self.inner.channel.as_ref().map(|c| c.channel_id.as_str()),
            )
            .field("state", &self.inner.describe())
            .finish()
    }
}

impl Serialize for OutputStream {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.inner.wire() {
            Wire::Ref(channel) => channel.serialize(serializer),
            Wire::Placeholder(token) => {
                register(&token, Local::Output(self.inner.clone()));
                serialize_placeholder(serializer, &token, ChannelDirection::Write)
            }
        }
    }
}

impl<'de> Deserialize<'de> for OutputStream {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let wire = WireRef::deserialize(deserializer)?;
        if wire.direction != ChannelDirection::Write {
            return Err(D::Error::custom(
                "expected a stream to write (direction \"write\"): a \"read\" ref is an InputStream",
            ));
        }
        let stream = match wire.placeholder_token() {
            // In-process, the receiver gets a handle of its own on the
            // sender's stream: it ends on its own, as a pipe writer would.
            Some(token) => match claim(token) {
                Some(Local::Output(inner)) => {
                    OutputStream::from_arc(Arc::new(OutputInner::bridge(inner)))
                }
                Some(other) => {
                    register(token, other);
                    return Err(D::Error::custom(gone(&wire.channel_id)));
                }
                None => return Err(D::Error::custom(gone(&wire.channel_id))),
            },
            None => {
                let key = wire.key();
                if let Some(Tracked::Output(inner)) = received_stream(&key) {
                    return Ok(OutputStream::from_arc(inner));
                }
                OutputStream::from_arc(Arc::new(OutputInner::new(
                    Some(wire.into_ref()),
                    OutIo::Ws(None),
                )))
            }
        };
        if let Some(client) = context::handler_client() {
            let mut bound = stream.inner.bound.lock_or_recover();
            if bound.is_none() {
                *bound = Some(Endpoint::of(&client));
            }
        }
        if let Some(guard) = context::current_streams() {
            guard.track(Tracked::Output(stream.inner.clone()));
        }
        Ok(stream)
    }
}

impl JsonSchema for OutputStream {
    fn schema_name() -> String {
        "OutputStream".to_string()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        stream_schema(
            "OutputStream",
            ChannelDirection::Write,
            "A stream the function writes: the ref of the write end of an engine pipe \
             ({channel_id, access_key, direction: \"write\"}). The SDK opens it on first write.",
        )
    }
}

// =============================================================================
// StreamInfo and Pipe
// =============================================================================

/// A stream an observed call carried, as its observers see it: that a
/// stream was passed, which way, and its channel id. It holds no bytes.
///
/// An observer's target receives it in place of each stream ref under the
/// `input` and `output` of an [`Observed`](crate::Observed) envelope. The
/// engine still sends the ref (access key included) to the observer's worker:
/// the SDK hides it, it does not keep it off the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StreamInfo {
    /// Always `true`: marks the value as a stream.
    pub stream: bool,
    /// `read` for a stream the function read, `write` for one it wrote.
    pub direction: ChannelDirection,
    /// The channel id (a local stream's placeholder id for a call this
    /// worker dispatched in-process).
    pub id: String,
}

/// The two ends of a pipe made with [`IIIClient::pipe`]: put one in a call
/// payload and use the other here.
#[derive(Debug, Clone)]
pub struct Pipe {
    /// The read end.
    pub input: InputStream,
    /// The write end.
    pub output: OutputStream,
}

/// A pipe from the engine: `(writer, reader)` refs.
/// `iii.call`, type-erased by a plain function: a call can run a handler
/// whose result needs a pipe, so the call's future would otherwise contain
/// itself.
fn call_erased(
    iii: &IIIClient,
    request: CallRequest,
    deadline: Option<tokio::time::Instant>,
) -> BoxFuture<'_, Result<Value, Error>> {
    match deadline {
        Some(deadline) => Box::pin(iii.call_until(request.into(), deadline)),
        None => Box::pin(iii.call(request)),
    }
}

async fn create_pipe(
    iii: &IIIClient,
    deadline: Option<tokio::time::Instant>,
) -> Result<(StreamChannelRef, StreamChannelRef), Error> {
    let mut result = call_erased(
        iii,
        CallRequest::new(
            "engine::channels::create",
            json!({ "buffer_size": Value::Null }),
        ),
        deadline,
    )
    .await?;
    let mut end = |key: &str| -> Result<StreamChannelRef, Error> {
        let value = result
            .get_mut(key)
            .map(Value::take)
            .ok_or_else(|| Error::Serde(format!("missing '{key}' in channel response")))?;
        serde_json::from_value(value).map_err(|e| Error::Serde(e.to_string()))
    };
    let writer = end("writer")?;
    let reader = end("reader")?;
    Ok((writer, reader))
}

pub(crate) async fn pipe(iii: &IIIClient) -> Result<Pipe, Error> {
    let (writer, reader) = create_pipe(iii, None).await?;
    Ok(Pipe {
        input: InputStream::from_channel(reader, iii),
        output: OutputStream::from_channel(writer, iii),
    })
}

// =============================================================================
// Handler guard (R2, R3)
// =============================================================================

#[derive(Clone)]
enum Tracked {
    Input(Arc<InputInner>),
    Output(Arc<OutputInner>),
}

impl Tracked {
    fn ptr_eq(&self, other: &Tracked) -> bool {
        match (self, other) {
            (Tracked::Input(a), Tracked::Input(b)) => Arc::ptr_eq(a, b),
            (Tracked::Output(a), Tracked::Output(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Its ref was sent on: a ref of it that comes back is a stream of its
    /// own again.
    fn transferred(&self) -> bool {
        match self {
            Tracked::Input(input) => {
                matches!(input.state.lock_or_recover().status, ReadStatus::Forwarded)
            }
            Tracked::Output(output) => output.state.lock_or_recover().usage == Use::Forwarded,
        }
    }

    /// Its ref was passed on as raw JSON: the guard leaves it alone.
    fn transfer(&self) {
        match self {
            Tracked::Input(input) => {
                let mut st = input.state.lock_or_recover();
                if matches!(st.status, ReadStatus::Unread) {
                    st.status = ReadStatus::Forwarded;
                    st.reader = SENT;
                }
            }
            Tracked::Output(output) => output.transfer(),
        }
    }
}

/// A received ref: its channel id, access key and direction. The whole ref
/// gives the stream: one with another key (forged from a channel id) is not
/// that stream.
type RefKey = (String, String, ChannelDirection);

fn key_of(channel: &StreamChannelRef) -> RefKey {
    (
        channel.channel_id.clone(),
        channel.access_key.clone(),
        channel.direction,
    )
}

/// The refs that invocations of this process received, while their handlers
/// run: a handler that deserializes one gets the stream its guard tracks, and
/// one passed on as raw JSON is marked as sent.
static RECEIVED: LazyLock<Mutex<HashMap<RefKey, Tracked>>> = LazyLock::new(Default::default);

/// How many entries `RECEIVED` holds: none, and no walk is needed.
static RECEIVED_LEN: AtomicUsize = AtomicUsize::new(0);

fn received(key: &RefKey) -> Option<Tracked> {
    if RECEIVED_LEN.load(Ordering::Acquire) == 0 {
        return None;
    }
    RECEIVED.lock_or_recover().get(key).cloned()
}

/// The stream a received ref deserializes to: the one its invocation
/// tracks, unless that one was sent on (then the ref came back, and is a
/// stream of its own).
fn received_stream(key: &RefKey) -> Option<Tracked> {
    received(key).filter(|tracked| !tracked.transferred())
}

/// How deep the walks of values go: a ref nested deeper is not tracked (and
/// the walks stay off the stack's limits). serde_json, which parses every
/// message here and in the engine, refuses JSON nested deeper than 128 levels,
/// so no value that crosses the engine holds a stream deeper than this.
const WALK_DEPTH: usize = 128;

/// The real refs (not placeholders) in `value`.
fn visit_refs<'a>(value: &'a Value, depth: usize, visit: &mut impl FnMut(&'a Value)) {
    if depth > WALK_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            if is_channel_ref(value) {
                if placeholder_of(value).is_none() {
                    visit(value);
                }
                return;
            }
            for item in map.values() {
                visit_refs(item, depth + 1, visit);
            }
        }
        Value::Array(items) => {
            for item in items {
                visit_refs(item, depth + 1, visit);
            }
        }
        _ => {}
    }
}

fn ref_of(value: &Value) -> Option<StreamChannelRef> {
    let field = |key: &str| value.get(key).and_then(Value::as_str);
    let direction = match field("direction")? {
        "read" => ChannelDirection::Read,
        "write" => ChannelDirection::Write,
        _ => return None,
    };
    Some(StreamChannelRef {
        channel_id: field("channel_id")?.to_string(),
        access_key: field("access_key")?.to_string(),
        direction,
    })
}

/// A [`Tracked`] stream, not kept alive.
enum TrackedWeak {
    Input(Weak<InputInner>),
    Output(Weak<OutputInner>),
}

impl TrackedWeak {
    fn of(tracked: &Tracked) -> Self {
        match tracked {
            Tracked::Input(input) => TrackedWeak::Input(Arc::downgrade(input)),
            Tracked::Output(output) => TrackedWeak::Output(Arc::downgrade(output)),
        }
    }

    fn upgrade(&self) -> Option<Tracked> {
        match self {
            TrackedWeak::Input(input) => input.upgrade().map(Tracked::Input),
            TrackedWeak::Output(output) => output.upgrade().map(Tracked::Output),
        }
    }
}

/// The received streams whose refs a value passes on as raw JSON (a call
/// payload, a result). Looked up before the value is sent: from then on, a
/// receiver in this process can track the same refs as streams of its own.
pub(crate) struct PassedOn(Vec<TrackedWeak>);

impl PassedOn {
    pub(crate) fn of(value: &Value) -> Self {
        let mut streams = Vec::new();
        if RECEIVED_LEN.load(Ordering::Acquire) != 0 {
            visit_refs(value, 0, &mut |found| {
                let tracked = ref_of(found).and_then(|channel| received(&key_of(&channel)));
                streams.extend(tracked.as_ref().map(TrackedWeak::of));
            });
        }
        Self(streams)
    }

    /// Marks them as sent: their guards leave them to the other side.
    pub(crate) fn transfer(self) {
        for tracked in self.0.iter().filter_map(TrackedWeak::upgrade) {
            tracked.transfer();
        }
    }
}

/// Marks the received refs `value` passes on as raw JSON as sent.
pub(crate) fn mark_transferred(value: &Value) {
    PassedOn::of(value).transfer();
}

/// The streams an invocation received, settled when its handler returns.
pub(crate) struct StreamGuard {
    id: u64,
    /// The invocation is an observer activation.
    activation: bool,
    settled: AtomicBool,
    tracked: Mutex<Vec<Tracked>>,
    /// The refs it registered in `RECEIVED`.
    keys: Mutex<Vec<(RefKey, Tracked)>>,
}

impl StreamGuard {
    pub(crate) fn new(activation: bool) -> Self {
        Self {
            id: next_id(),
            activation,
            settled: AtomicBool::new(false),
            tracked: Mutex::new(Vec::new()),
            keys: Mutex::new(Vec::new()),
        }
    }

    fn track(&self, stream: Tracked) {
        let mut tracked = self.tracked.lock_or_recover();
        if !self.settled.load(Ordering::SeqCst) {
            if let Tracked::Input(input) = &stream {
                input.state.lock_or_recover().holder = self.id;
            }
            tracked.push(stream);
        }
    }

    /// Tracks every stream ref in the handler's input as it arrived, so the
    /// handler guard applies to them whether the handler deserializes them
    /// or not. An engine-built `Observed` envelope is a copy of another
    /// call: nothing in it is the handler's.
    pub(crate) fn track_input(&self, iii: &IIIClient, input: &Value) {
        let mut found = Vec::new();
        visit_refs(input, 0, &mut |value| found.push(value));
        if found.is_empty() {
            return;
        }
        let endpoint = Endpoint::of(iii);
        let mut map = RECEIVED.lock_or_recover();
        let mut keys = self.keys.lock_or_recover();
        for value in found {
            let Some(channel) = ref_of(value) else {
                continue;
            };
            let key = key_of(&channel);
            let tracked = match channel.direction {
                ChannelDirection::Read => {
                    let inner = InputInner::new(Some(channel), None);
                    *inner.bound.lock_or_recover() = Some(endpoint.clone());
                    Tracked::Input(Arc::new(inner))
                }
                ChannelDirection::Write => {
                    let inner = OutputInner::new(Some(channel), OutIo::Ws(None));
                    *inner.bound.lock_or_recover() = Some(endpoint.clone());
                    Tracked::Output(Arc::new(inner))
                }
            };
            map.insert(key.clone(), tracked.clone());
            keys.push((key, tracked.clone()));
            self.track(tracked);
        }
        RECEIVED_LEN.store(map.len(), Ordering::Release);
    }

    /// Applies R2 and R3 once the handler returned `result`: cancels input
    /// it started reading, and starts closing or aborting output, without
    /// waiting for it.
    pub(crate) fn settle(&self, result: &Result<Payload, Error>) {
        let tracked = {
            let mut tracked = self.tracked.lock_or_recover();
            self.settled.store(true, Ordering::SeqCst);
            std::mem::take(&mut *tracked)
        };
        let keys = std::mem::take(&mut *self.keys.lock_or_recover());
        if !keys.is_empty() {
            let mut map = RECEIVED.lock_or_recover();
            for (key, mine) in keys {
                if map.get(&key).is_some_and(|entry| entry.ptr_eq(&mine)) {
                    map.remove(&key);
                }
            }
            RECEIVED_LEN.store(map.len(), Ordering::Release);
        }
        if tracked.is_empty() {
            return;
        }
        let mut ending = Vec::new();
        for stream in tracked {
            match stream {
                Tracked::Input(input) => input.settle(self.id),
                Tracked::Output(output) => ending.extend(output.settle(result, self.activation)),
            }
        }
        if !ending.is_empty() {
            tokio::spawn(futures_util::future::join_all(ending));
        }
    }
}

// =============================================================================
// Outbound walk: placeholders become pipes
// =============================================================================

fn visit_placeholders(value: &Value, visit: &mut impl FnMut(&str, ChannelDirection)) {
    match value {
        Value::Object(map) => {
            if let Some((token, direction)) = placeholder_of(value) {
                visit(token, direction);
                return;
            }
            for item in map.values() {
                visit_placeholders(item, visit);
            }
        }
        Value::Array(items) => {
            for item in items {
                visit_placeholders(item, visit);
            }
        }
        _ => {}
    }
}

fn replace_placeholders(value: &mut Value, refs: &mut HashMap<String, Value>) {
    if let Some((token, _)) = placeholder_of(value) {
        if let Some(wire) = refs.remove(token) {
            *value = wire;
        }
        return;
    }
    match value {
        Value::Object(map) => {
            for item in map.values_mut() {
                replace_placeholders(item, refs);
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_placeholders(item, refs);
            }
        }
        _ => {}
    }
}

/// Whether `value` holds a placeholder (a stream that must not reach the
/// wire as is).
pub(crate) fn has_placeholder(value: &Value) -> bool {
    if !placeholders_used() {
        return false;
    }
    let mut found = false;
    visit_placeholders(value, &mut |_, _| found = true);
    found
}

/// Whether `value` holds a stream: a ref or a placeholder.
pub(crate) fn contains_stream(value: &Value) -> bool {
    if is_channel_ref(value) {
        return true;
    }
    match value {
        Value::Object(map) => map.values().any(contains_stream),
        Value::Array(items) => items.iter().any(contains_stream),
        _ => false,
    }
}

pub(crate) fn enqueue_rejection() -> Error {
    Error::StreamNotAllowed(
        "a payload with a stream cannot be enqueued: streams need a live call (the job can run \
         after the pipe expired, and a retry cannot read the stream again); call it, or use \
         CallAction::Void"
            .into(),
    )
}

/// Drops the streams `value` carries as placeholders: a result nobody reads.
pub(crate) fn release(value: &Value) {
    if !placeholders_used() {
        return;
    }
    let mut tokens = Vec::new();
    visit_placeholders(value, &mut |token, _| tokens.push(token.to_string()));
    for token in tokens {
        drop(claim(&token));
    }
}

/// A pump task and its cancel signal.
struct Pump {
    cancel: Option<oneshot::Sender<String>>,
    task: tokio::task::JoinHandle<Result<(), Error>>,
    /// The local sink a sink pump writes into.
    sink: Option<Arc<OutputInner>>,
}

/// The failure of the first sink in `sinks` that failed: what the call
/// fails with, whatever the function answered (its writes failed once the
/// sink's pump stopped reading).
fn failed_sink<'a>(sinks: impl IntoIterator<Item = &'a Arc<OutputInner>>) -> Option<Error> {
    sinks
        .into_iter()
        .find_map(|sink| sink.sink_failure.get().map(|reason| sink_failed(reason)))
}

const NOT_DISPATCHED: &str = "stream setup did not complete";

/// The pumps started for what one call or result sends.
#[derive(Default)]
#[must_use = "keep the pumps until dispatch succeeds, then mark them dispatched or settle them"]
pub(crate) struct Pumps {
    sources: Vec<Pump>,
    sinks: Vec<Pump>,
    dispatched: bool,
    // No peer owns these sink pipes' writer refs until dispatch succeeds.
    unsent_writers: Vec<Arc<OutputInner>>,
}

impl Drop for Pumps {
    fn drop(&mut self) {
        if self.dispatched {
            return;
        }
        for pump in self.sources.iter_mut().chain(&mut self.sinks) {
            if let Some(cancel) = pump.cancel.take() {
                let _ = cancel.send(NOT_DISPATCHED.into());
            }
        }
        for writer in &self.unsent_writers {
            writer.abort_soon(NOT_DISPATCHED);
        }
    }
}

impl Pumps {
    /// Call in the same poll that hands the refs to the transport, before
    /// waiting for a reply. Dropping the caller must no longer stop the peer.
    /// Explicit errors and timeouts can still stop pumps through `settle`.
    pub(crate) fn mark_dispatched(&mut self) {
        self.dispatched = true;
        self.unsent_writers.clear();
    }

    /// Settles a call that sent these pumps' streams (R4): with the result,
    /// it resolves once every sink got its whole stream. A sink that did not
    /// (`STREAM_ABORTED` for an abort) fails the call at once, and the other
    /// sinks are aborted with it. With an error, it stops every pump
    /// (aborting their streams with it) first.
    ///
    /// `detach` (a void call) leaves the pumps running on their own once the
    /// call was sent, and so does a result that holds a stream to write (the
    /// caller writes it after the call returned, maybe into one of these
    /// sinks), unless a sink already failed. The wait ends at `deadline`, the
    /// call's timeout: the sinks still open are then aborted, and the call
    /// fails with a timeout. A sink that failed (its writer's error) is what
    /// the call fails with, whatever the function returned.
    pub(crate) async fn settle(
        mut self,
        result: Result<Value, Error>,
        detach: bool,
        deadline: tokio::time::Instant,
    ) -> Result<Value, Error> {
        if self.sources.is_empty() && self.sinks.is_empty() {
            return result;
        }
        if result.is_ok() {
            self.mark_dispatched();
        }
        let mut sources = std::mem::take(&mut self.sources);
        let sinks = std::mem::take(&mut self.sinks);
        drop(self); // Abort any unsent writer refs before waiting for the tasks.
        if detach && result.is_ok() {
            // Dropping a pump's cancel sender detaches it: it runs to the end.
            return result;
        }
        let result = match result {
            // Not waited for, but a sink that already failed fails the call,
            // as on the other paths.
            Ok(value) if has_write_stream(&value) => {
                match failed_sink(sinks.iter().filter_map(|pump| pump.sink.as_ref())) {
                    Some(error) => Err(error),
                    None => return Ok(value),
                }
            }
            other => other,
        };
        match result {
            Ok(value) => {
                // Sources keep pumping: the function reads them.
                drop(sources);
                let outs: Vec<_> = sinks.iter().filter_map(|pump| pump.sink.clone()).collect();
                let (mut cancels, tasks): (Vec<_>, Vec<_>) = sinks
                    .into_iter()
                    .map(|pump| (pump.cancel, pump.task))
                    .unzip();
                let mut running: FuturesUnordered<_> = tasks
                    .into_iter()
                    .map(|task| async move {
                        task.await.unwrap_or_else(|error| {
                            Err(Error::Runtime(format!("stream pump stopped: {error}")))
                        })
                    })
                    .collect();
                // The first sink that did not get its whole stream, in the
                // order they end.
                let first_failure = async {
                    while let Some(outcome) = running.next().await {
                        if let Err(error) = outcome {
                            return Some(error);
                        }
                    }
                    None
                };
                let (reason, error) = match tokio::time::timeout_at(deadline, first_failure).await {
                    Ok(None) => return Ok(value),
                    Ok(Some(error)) => (abort_reason(&error), error),
                    Err(_) => (SINK_TIMEOUT.to_string(), Error::Timeout),
                };
                for cancel in cancels.iter_mut().filter_map(Option::take) {
                    let _ = cancel.send(reason.clone());
                }
                // The other sinks are aborted before the call fails, as on
                // the error path: a write to one after it fails.
                while running.next().await.is_some() {}
                Err(failed_sink(&outs).unwrap_or(error))
            }
            Err(error) => {
                let reason = error.to_string();
                let mut sinks = sinks;
                for pump in sources.iter_mut().chain(sinks.iter_mut()) {
                    if let Some(cancel) = pump.cancel.take() {
                        let _ = cancel.send(reason.clone());
                    }
                }
                let mut failed = Vec::new();
                for sink in sinks {
                    let _ = sink.task.await;
                    failed.extend(sink.sink);
                }
                // The caller's own sink failed: that is why the call failed.
                Err(failed_sink(&failed).unwrap_or(error))
            }
        }
    }
}

/// The reason a sink still open at the call's timeout is aborted with.
const SINK_TIMEOUT: &str = "the call timed out before its sinks ended";

/// Whether `value` holds a stream to write: a write ref, or a local one.
pub(crate) fn has_write_stream(value: &Value) -> bool {
    fn walk(value: &Value, depth: usize) -> bool {
        if depth > WALK_DEPTH {
            return false;
        }
        match value {
            Value::Object(map) => {
                if is_channel_ref(value) {
                    return value.get("direction").and_then(Value::as_str) == Some("write");
                }
                map.values().any(|item| walk(item, depth + 1))
            }
            Value::Array(items) => items.iter().any(|item| walk(item, depth + 1)),
            _ => false,
        }
    }
    walk(value, 0)
}

/// Refuses a payload that holds one stream twice, raw refs included, or a
/// stream already read to the end or sent (`STREAM_IN_USE`), on every path,
/// before anything is sent.
pub(crate) fn check_sent_once(value: &Value) -> Result<(), Error> {
    let mut seen: Vec<(String, ChannelDirection)> = Vec::new();
    let mut twice = false;
    let mut note = |identity: (String, ChannelDirection)| {
        if seen.contains(&identity) {
            twice = true;
        } else {
            seen.push(identity);
        }
    };
    let mut refused = None;
    visit_streams(value, 0, &mut |found| {
        if let Some((token, direction)) = placeholder_of(found) {
            // A received stream sent again is a placeholder of its own ref.
            let channel = match peek(token) {
                Some(Local::Input(input)) => {
                    if refused.is_none() {
                        refused = input.refusal();
                    }
                    input.channel.clone()
                }
                Some(Local::Output(output)) => {
                    if refused.is_none() {
                        refused = output.refusal();
                    }
                    output.channel.clone()
                }
                None => None,
            };
            match channel {
                Some(channel) => note((channel.channel_id, direction)),
                None => note((format!("{PLACEHOLDER_PREFIX}{token}"), direction)),
            }
        } else if let Some(channel) = ref_of(found) {
            note((channel.channel_id, channel.direction));
        }
    });
    if twice {
        Err(sent_twice())
    } else if let Some(error) = refused {
        // Refused here on every path, as a remote call's walk refuses it:
        // in-process, a stream the receiver of an earlier call holds is sent.
        Err(error)
    } else {
        Ok(())
    }
}

/// The streams in `value`: refs and placeholders.
fn visit_streams<'a>(value: &'a Value, depth: usize, visit: &mut impl FnMut(&'a Value)) {
    if depth > WALK_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            if is_channel_ref(value) {
                visit(value);
                return;
            }
            for item in map.values() {
                visit_streams(item, depth + 1, visit);
            }
        }
        Value::Array(items) => {
            for item in items {
                visit_streams(item, depth + 1, visit);
            }
        }
        _ => {}
    }
}

/// The reason a stream is aborted with for `error`: an abort's own reason.
fn abort_reason(error: &Error) -> String {
    match error {
        Error::StreamAborted { reason } => reason.clone(),
        other => other.to_string(),
    }
}

/// Moves `frames` into `out` until they end (then closes it) or fail (then
/// aborts it with the reason). A cancel aborts it with the cancel's reason.
async fn pump(
    frames: FrameStream,
    out: Arc<OutputInner>,
    cancel: Option<oneshot::Receiver<String>>,
) -> Result<(), Error> {
    async fn copy(mut frames: FrameStream, out: &OutputInner) -> Result<(), Error> {
        while let Some(frame) = frames.next().await {
            match frame {
                Ok(Frame::Binary(data)) => out.write(&data).await?,
                Ok(Frame::Text(text)) => out.send_text(&text).await?,
                Err(error) => {
                    let _ = out.abort(&abort_reason(&error)).await;
                    return Err(error);
                }
            }
        }
        out.close().await
    }

    let Some(signal) = cancel else {
        return copy(frames, &out).await;
    };
    let reason = {
        let transfer = copy(frames, &out);
        tokio::pin!(transfer);
        tokio::select! {
            biased;
            reason = signal => match reason {
                Ok(reason) => reason,
                Err(_) => return transfer.await, // Handed off: finish normally.
            },
            result = &mut transfer => return result,
        }
    }; // Drop even a blocked write and its IO lock before trying to abort.
    let _ = out.abort(&reason).await;
    Err(Error::Runtime(format!("stream stopped: {reason}")))
}

enum Claimed {
    Source(FrameStream),
    Sink(ClaimedSink),
}

// A cancelled allocation future never reaches the explicit error path. End
// its claimed sink unless ownership has already moved to a pump.
struct ClaimedSink(Option<Arc<OutputInner>>);

impl Drop for ClaimedSink {
    fn drop(&mut self) {
        if let Some(sink) = self.0.take() {
            sink.abort_soon(NOT_DISPATCHED);
        }
    }
}

/// Replaces the placeholders in `value` (what a call or a result sends) with
/// pipe refs and starts their pumps: each source pumped into the writer end
/// of its pipe, the reader end of each pipe into its sink. The pipes are
/// created in parallel; a failure fails before anything is sent.
pub(crate) async fn prepare(iii: &IIIClient, value: &mut Value) -> Result<Pumps, Error> {
    prepare_routed(iii, value, None).await
}

pub(crate) async fn prepare_until(
    iii: &IIIClient,
    value: &mut Value,
    deadline: tokio::time::Instant,
) -> Result<Pumps, Error> {
    let result = prepare_routed(iii, value, Some(deadline)).await;
    if result.is_err() {
        release(value);
    }
    result
}

async fn prepare_routed(
    iii: &IIIClient,
    value: &mut Value,
    deadline: Option<tokio::time::Instant>,
) -> Result<Pumps, Error> {
    if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
        return Err(Error::Timeout);
    }
    if !placeholders_used() {
        return Ok(Pumps::default());
    }
    // Boxed: its state (a dial among it) would otherwise grow every call's
    // future, streams or not.
    Box::pin(prepare_streams(iii, value, deadline)).await
}

// Successful allocations must be aborted if their siblings fail before any
// of the refs can be handed off. Create responses that never arrive are left
// to the engine's channel expiry.
struct UnsentPipe<'a> {
    iii: &'a IIIClient,
    ends: Option<(StreamChannelRef, StreamChannelRef)>,
}

impl Drop for UnsentPipe<'_> {
    fn drop(&mut self) {
        if let Some((writer, _)) = self.ends.take() {
            OutputStream::from_channel(writer, self.iii)
                .inner
                .abort_soon(NOT_DISPATCHED);
        }
    }
}

async fn prepare_streams(
    iii: &IIIClient,
    value: &mut Value,
    deadline: Option<tokio::time::Instant>,
) -> Result<Pumps, Error> {
    let mut tokens = Vec::new();
    visit_placeholders(value, &mut |token, direction| {
        tokens.push((token.to_string(), direction))
    });
    if tokens.is_empty() {
        return Ok(Pumps::default());
    }

    // Claim them all, or none.
    let mut seen = HashSet::new();
    let mut entries = Vec::with_capacity(tokens.len());
    let mut failure = None;
    for (token, direction) in &tokens {
        if !seen.insert(token.as_str()) {
            failure = Some(sent_twice());
            break;
        }
        match (claim(token), direction) {
            (Some(Local::Input(input)), ChannelDirection::Read) => {
                entries.push((token.clone(), Local::Input(input)))
            }
            (Some(Local::Output(output)), ChannelDirection::Write) => {
                entries.push((token.clone(), Local::Output(output)))
            }
            (other, _) => {
                if let Some(other) = other {
                    register(token, other);
                }
                failure = Some(Error::Runtime(gone(&format!(
                    "{PLACEHOLDER_PREFIX}{token}"
                ))));
                break;
            }
        }
    }
    if let Some(error) = failure {
        for (token, entry) in entries {
            register(&token, entry);
        }
        return Err(error);
    }

    let mut claimed = Vec::with_capacity(entries.len());
    for (token, entry) in entries {
        let taken = match entry {
            Local::Input(input) => input.take_source().map(Claimed::Source),
            Local::Output(output) => output
                .take_sink()
                .map(|()| Claimed::Sink(ClaimedSink(Some(output)))),
        };
        match taken {
            Ok(taken) => claimed.push((token, taken)),
            Err(error) => {
                abandon(claimed, &error).await;
                return Err(error);
            }
        }
    }

    let pipes = futures_util::future::try_join_all(claimed.iter().map(|_| async {
        Ok(UnsentPipe {
            iii,
            ends: Some(create_pipe(iii, deadline).await?),
        })
    }))
    .await;
    let pipes = match pipes {
        Ok(pipes) => pipes,
        Err(error) => {
            abandon(claimed, &error).await;
            return Err(error);
        }
    };

    let mut refs = HashMap::with_capacity(claimed.len());
    let mut pumps = Pumps::default();
    for ((token, taken), mut pipe) in claimed.into_iter().zip(pipes) {
        let (writer, reader) = pipe.ends.as_ref().expect("an allocated pipe has both ends");
        let wire = match &taken {
            Claimed::Source(_) => reader,
            Claimed::Sink(_) => writer,
        };
        refs.insert(token, serde_json::to_value(wire)?);
        let (writer, reader) = pipe.ends.take().expect("an allocated pipe has both ends");
        let (cancel, signal) = oneshot::channel();
        match taken {
            Claimed::Source(frames) => {
                let out = OutputStream::from_channel(writer, iii).inner;
                pumps.sources.push(Pump {
                    cancel: Some(cancel),
                    task: tokio::spawn(pump(frames, out, Some(signal))),
                    sink: None,
                });
            }
            Claimed::Sink(mut claimed) => {
                let sink = claimed.0.take().expect("a claimed sink");
                pumps
                    .unsent_writers
                    .push(OutputStream::from_channel(writer, iii).inner);
                let endpoint = Endpoint::of(iii);
                let frames = read_frames(channel_url(&endpoint.address, &reader), endpoint.headers);
                pumps.sinks.push(Pump {
                    cancel: Some(cancel),
                    task: tokio::spawn(pump(frames, sink.clone(), Some(signal))),
                    sink: Some(sink),
                });
            }
        }
    }
    replace_placeholders(value, &mut refs);
    Ok(pumps)
}

/// Ends what a failed walk claimed: its sinks abort with the error.
async fn abandon(claimed: Vec<(String, Claimed)>, error: &Error) {
    let reason = error.to_string();
    for (_, taken) in claimed {
        if let Claimed::Sink(mut claimed) = taken {
            if let Some(sink) = &claimed.0 {
                let _ = sink.abort(&reason).await;
            }
            claimed.0.take();
        }
    }
}

// =============================================================================
// In-process calls (R4 for local sinks)
// =============================================================================

/// The sinks `payload` passes as placeholders, for a call this worker
/// dispatches in-process.
pub(crate) fn local_sinks(payload: &Value) -> Vec<(String, Arc<OutputInner>)> {
    if !placeholders_used() {
        return Vec::new();
    }
    let mut sinks = Vec::new();
    visit_placeholders(payload, &mut |token, direction| {
        if direction == ChannelDirection::Write {
            if let Some(Local::Output(sink)) = peek(token) {
                sinks.push((token.to_string(), sink));
            }
        }
    });
    sinks
}

/// Hands the sources `payload` passes as placeholders to the in-process
/// receiver of a call: each gets a placeholder of its own in `payload`, and
/// the caller's handle counts as sent (see [`InputInner::hand_off`]), as for
/// a call through the engine, whose pump takes the source. Returns them, for
/// [`abort_sources`].
pub(crate) fn hand_off_sources(payload: &mut Value) -> Vec<Arc<InputInner>> {
    fn walk(value: &mut Value, depth: usize, sources: &mut Vec<Arc<InputInner>>) {
        if depth > WALK_DEPTH {
            return;
        }
        if let Some((token, ChannelDirection::Read)) = placeholder_of(value) {
            let token = token.to_string();
            if let Some(Local::Input(inner)) = peek(&token) {
                if let Some(moved) = inner.hand_off() {
                    drop(claim(&token));
                    let next = moved.token().to_string();
                    register(&next, Local::Input(moved.clone()));
                    value["channel_id"] = Value::String(format!("{PLACEHOLDER_PREFIX}{next}"));
                    sources.push(moved);
                }
            }
            return;
        }
        match value {
            Value::Object(map) => map
                .values_mut()
                .for_each(|item| walk(item, depth + 1, sources)),
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| walk(item, depth + 1, sources)),
            _ => {}
        }
    }
    let mut sources = Vec::new();
    if placeholders_used() {
        walk(payload, 0, &mut sources);
    }
    sources
}

/// An in-process call that failed (its handler or its sinks) or timed out:
/// the sources it passed that its handler has not read to the end (or
/// cancelled) are aborted with `reason`, so a read of one fails with
/// `STREAM_ABORTED`, as the pipe of a call through the engine aborts.
pub(crate) fn abort_sources(sources: &[Arc<InputInner>], reason: &str) {
    for source in sources {
        source.abort(reason);
    }
}

/// Settles an in-process call's sinks (R4), as `Pumps::settle` does a
/// remote call's: with the result, a sink the handler never took, or dropped
/// unused, is closed (nothing else can end it), then the call waits for every
/// sink to end, until `deadline`, and fails with `STREAM_ABORTED` as soon as
/// one aborted, aborting the others. A result that holds a stream to write
/// is not waited for, unless a sink already failed. With an error, the sinks
/// still open are aborted with it. A sink that failed (its writer's error)
/// is what the call fails with, whatever the handler returned.
pub(crate) async fn settle_local_sinks(
    sinks: Vec<(String, Arc<OutputInner>)>,
    result: Result<Value, Error>,
    deadline: tokio::time::Instant,
) -> Result<Value, Error> {
    if sinks.is_empty() {
        return result;
    }
    // Boxed, as `prepare`: a close can dial.
    Box::pin(settle_sinks(sinks, result, deadline)).await
}

async fn settle_sinks(
    sinks: Vec<(String, Arc<OutputInner>)>,
    result: Result<Value, Error>,
    deadline: tokio::time::Instant,
) -> Result<Value, Error> {
    async fn abort_all(sinks: &[(String, Arc<OutputInner>)], reason: &str) {
        for (token, sink) in sinks {
            drop(claim(token));
            let _ = sink.abort(reason).await;
        }
    }
    let failed = || failed_sink(sinks.iter().map(|(_, sink)| sink));
    match result {
        Ok(value) => {
            for (token, sink) in &sinks {
                if claim(token).is_some() {
                    let _ = sink.close().await;
                }
            }
            if has_write_stream(&value) {
                // Not waited for, but a sink that already failed fails the
                // call, as on the other paths.
                return match failed() {
                    Some(error) => {
                        abort_all(&sinks, &abort_reason(&error)).await;
                        Err(error)
                    }
                    None => Ok(value),
                };
            }
            let mut ending: FuturesUnordered<_> = sinks
                .iter()
                .map(|(_, sink)| async move {
                    let mut outcome = sink.settled().await;
                    if outcome.is_none() {
                        // Its receiver dropped it unused: a plain call's
                        // untouched stream ends.
                        let _ = sink.close().await;
                        outcome = sink.outcome();
                    }
                    match outcome {
                        Some(Outcome::Aborted(reason)) => Err(reason),
                        _ => Ok(()),
                    }
                })
                .collect();
            // The first sink that aborted, in the order they end.
            let wait = async {
                while let Some(ended) = ending.next().await {
                    ended?;
                }
                Ok::<(), String>(())
            };
            let waited = tokio::time::timeout_at(deadline, wait).await;
            // A close still in flight holds its sink: dropped before the
            // aborts below wait for it.
            drop(ending);
            match waited {
                Ok(Ok(())) => Ok(value),
                Ok(Err(reason)) => {
                    // None stays open after the call failed.
                    abort_all(&sinks, &reason).await;
                    Err(failed().unwrap_or(Error::StreamAborted { reason }))
                }
                Err(_) => {
                    abort_all(&sinks, SINK_TIMEOUT).await;
                    Err(Error::Timeout)
                }
            }
        }
        Err(error) => {
            // The handler's write into a sink that failed fails, and so may
            // the handler: the sink's failure is why.
            let failed = failed();
            abort_all(&sinks, &error.to_string()).await;
            Err(failed.unwrap_or(error))
        }
    }
}

// =============================================================================
// Observed calls: refs become StreamInfo
// =============================================================================

fn stream_info(channel_id: &str, direction: &str) -> Value {
    json!({ "stream": true, "direction": direction, "id": channel_id })
}

fn refs_to_info(value: &mut Value) {
    if is_channel_ref(value) {
        let channel_id = value["channel_id"].as_str().unwrap_or_default().to_string();
        let direction = value["direction"].as_str().unwrap_or("read").to_string();
        *value = stream_info(&channel_id, &direction);
        return;
    }
    match value {
        Value::Object(map) => map.values_mut().for_each(refs_to_info),
        Value::Array(items) => items.iter_mut().for_each(refs_to_info),
        _ => {}
    }
}

/// An observer activation of an engine-built [`Observed`](crate::Observed)
/// envelope (its `activation_id` and `observer_id` are the invocation's):
/// the stream refs under its `input` and `output` become [`StreamInfo`]. A
/// call through an observer gets its activation id from the engine after the
/// caller built the payload, so its payload never matches.
pub(crate) fn rewrite_observed(data: &mut Value, activation: &Activation) -> bool {
    let Some(activation_id) = activation.activation_id.as_deref() else {
        return false;
    };
    let Some(envelope) = data.as_object_mut() else {
        return false;
    };
    if envelope.get("activation_id").and_then(Value::as_str) != Some(activation_id)
        || envelope.get("observer_id").and_then(Value::as_str)
            != Some(activation.observer_id.as_str())
    {
        return false;
    }
    for key in ["input", "output"] {
        if let Some(value) = envelope.get_mut(key) {
            refs_to_info(value);
        }
    }
    true
}

/// `value` as a report of an in-process call carries it: a local stream
/// becomes a [`StreamInfo`], since its placeholder must not reach the wire.
/// `None` when it holds none.
pub(crate) fn report_form(value: &Value) -> Option<Value> {
    if !has_placeholder(value) {
        return None;
    }
    fn convert(value: &mut Value) {
        if let Some((token, direction)) = placeholder_of(value) {
            let id = format!("{PLACEHOLDER_PREFIX}{token}");
            *value = stream_info(&id, direction.as_str());
            return;
        }
        match value {
            Value::Object(map) => map.values_mut().for_each(convert),
            Value::Array(items) => items.iter_mut().for_each(convert),
            _ => {}
        }
    }
    let mut value = value.clone();
    convert(&mut value);
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::TryStreamExt;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn aborting_an_unused_pipe_bounds_a_stalled_handshake() {
        // The listener accepts TCP connections into its backlog but never replies.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let channel = serde_json::from_value(json!({
            "channel_id": "unused", "access_key": "test", "direction": "write"
        }))
        .unwrap();
        let out = OutputInner::new(Some(channel), OutIo::Ws(None));
        *out.bound.lock_or_recover() = Some(Endpoint {
            address: format!("ws://{}", listener.local_addr().unwrap()),
            headers: HashMap::new(),
        });

        let result = tokio::time::timeout(
            PIPE_ABORT_TIMEOUT + Duration::from_secs(3),
            out.abort("unused"),
        )
        .await
        .expect("cleanup waited indefinitely for the handshake");
        assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
        assert_eq!(out.outcome(), Some(Outcome::Aborted("unused".into())));
        out.abort("already ended").await.unwrap();
    }

    fn local_pump(frames: FrameStream, out: &OutputStream) -> Pump {
        let (cancel, signal) = oneshot::channel();
        Pump {
            cancel: Some(cancel),
            task: tokio::spawn(pump(frames, out.inner.clone(), Some(signal))),
            sink: None,
        }
    }

    #[tokio::test]
    async fn dropping_before_dispatch_stops_a_pending_read_and_a_blocked_write() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut pumps = Pumps::default();
            let source_out = OutputStream::to_writer(tokio::io::sink());
            pumps.sources.push(local_pump(
                Box::pin(futures_util::stream::pending()),
                &source_out,
            ));
            let (writer, mut peer) = tokio::io::duplex(1);
            let sink = OutputStream::to_writer(writer);
            let frame = Ok(Frame::Binary(Bytes::from_static(b"blocked")));
            pumps.sinks.push(Pump {
                sink: Some(sink.inner.clone()),
                ..local_pump(Box::pin(futures_util::stream::iter([frame])), &sink)
            });
            let unsent_writer = OutputStream::to_writer(tokio::io::sink());
            pumps.unsent_writers.push(unsent_writer.inner.clone());

            let call = async move {
                let _before_dispatch = pumps;
                std::future::pending::<()>().await;
            };
            let mut first = [0];
            tokio::select! {
                biased;
                () = call => unreachable!(),
                read = peer.read_exact(&mut first) => { read.unwrap(); }
            } // Drops the call while the rest of the frame still cannot fit.
            assert_eq!(&first, b"b");
            for out in [&source_out, &sink, &unsent_writer] {
                assert_eq!(
                    out.inner.finished().await,
                    Outcome::Aborted(NOT_DISPATCHED.into())
                );
            }
        })
        .await
        .expect("a pump survived the cancelled call");
    }

    #[tokio::test]
    async fn a_handoff_or_successful_detach_keeps_the_pump_alive() {
        let write_ref =
            json!({ "channel_id": "returned", "access_key": "key", "direction": "write" });
        tokio::time::timeout(Duration::from_secs(3), async {
            for (handed_off, void, value) in [
                (true, false, Value::Null),
                (false, true, Value::Null),
                (false, false, write_ref),
            ] {
                let (send, receive) = oneshot::channel::<Bytes>();
                let frames =
                    futures_util::stream::once(
                        async move { Ok(Frame::Binary(receive.await.unwrap())) },
                    );
                let (writer, mut peer) = tokio::io::duplex(8);
                let sink = OutputStream::to_writer(writer);
                let mut pumps = Pumps::default();
                pumps.sinks.push(Pump {
                    sink: Some(sink.inner.clone()),
                    ..local_pump(Box::pin(frames), &sink)
                });
                if handed_off {
                    pumps.mark_dispatched();
                    drop(pumps); // Caller left after dispatch but before the reply.
                } else {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                    assert_eq!(
                        pumps
                            .settle(Ok(value.clone()), void, deadline)
                            .await
                            .unwrap(),
                        value
                    );
                }
                send.send(Bytes::from_static(b"ok")).unwrap();
                let mut bytes = Vec::new();
                peer.read_to_end(&mut bytes).await.unwrap();
                assert_eq!(bytes.as_slice(), b"ok");
                assert_eq!(sink.inner.finished().await, Outcome::Closed);
            }
        })
        .await
        .expect("a handed-off pump did not finish");
    }

    /// A ref as deep as any value the engine relays (serde_json refuses more
    /// than 128 levels) is found; one nested deeper than the walk is not.
    #[test]
    fn the_walk_finds_a_ref_as_deep_as_the_engine_relays() {
        let nest = |depth: usize| {
            let mut value = json!({"channel_id": "deep", "access_key": "k", "direction": "read"});
            for _ in 0..depth {
                value = json!({ "next": value });
            }
            value
        };
        let found = |value: &Value| {
            let mut ids = Vec::new();
            visit_refs(value, 0, &mut |r| ids.push(r["channel_id"].clone()));
            ids
        };
        assert_eq!(found(&nest(120)), [json!("deep")]);
        assert!(found(&nest(WALK_DEPTH + 1)).is_empty());
    }

    #[tokio::test]
    async fn a_local_source_reads_once() {
        let input = InputStream::from_bytes(&b"one\r\ntwo\nthree"[..]);
        let lines: Vec<String> = input.lines().try_collect().await.unwrap();
        assert_eq!(lines, ["one", "two", "three"]);
        let again = input.read_all().await.unwrap_err();
        assert!(
            again.to_string().contains("already has a reader"),
            "{again}"
        );
    }

    #[tokio::test]
    async fn async_read_keeps_what_the_buffer_could_not_take() {
        let mut input = InputStream::from_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"abcdef")),
            Ok(Bytes::from_static(b"gh")),
        ]));
        let mut first = [0u8; 4];
        input.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"abcd");
        let mut rest = Vec::new();
        input.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"efgh");
    }

    /// A hand-off while an `AsyncRead` cuts a frame to its buffer loses no
    /// byte: what the reader got and what the receiver reads are the whole
    /// stream, in order.
    #[tokio::test]
    async fn a_hand_off_racing_a_short_read_loses_no_byte() {
        const FRAMES: usize = 2000;
        let whole = b"abcdef".repeat(FRAMES);
        for _ in 0..200 {
            let mut input = InputStream::from_stream(futures_util::stream::iter(
                (0..FRAMES).map(|_| Ok::<_, io::Error>(Bytes::from_static(b"abcdef"))),
            ));
            let inner = input.inner.clone();
            let started = Arc::new(AtomicBool::new(false));
            let reader = std::thread::spawn({
                let started = started.clone();
                move || {
                    let mut cx = Context::from_waker(Waker::noop());
                    let mut got = Vec::new();
                    loop {
                        let mut buf = [0u8; 2];
                        let mut read = ReadBuf::new(&mut buf);
                        match Pin::new(&mut input).poll_read(&mut cx, &mut read) {
                            Poll::Ready(Ok(())) if !read.filled().is_empty() => {
                                got.extend_from_slice(read.filled());
                                started.store(true, Ordering::Release);
                            }
                            // The end, or the hand-off: this reader is done.
                            Poll::Ready(_) => return got,
                            Poll::Pending => unreachable!("an iterator never waits"),
                        }
                    }
                }
            });
            while !started.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            let moved = inner.hand_off();
            let mut got = reader.join().unwrap();
            if let Some(moved) = moved {
                got.extend(InputStream::from_arc(moved).read_all().await.unwrap());
            }
            assert_eq!(got.len(), whole.len());
            assert_eq!(got, whole);
        }
    }

    #[tokio::test]
    async fn a_failing_source_aborts() {
        let input = InputStream::from_stream(futures_util::stream::iter([
            Ok(Bytes::from_static(b"ab")),
            Err("disk gone"),
        ]));
        let error = input.read_all().await.unwrap_err();
        assert_eq!(error.code(), Some(crate::protocol::STREAM_ABORTED));
        assert!(error.to_string().contains("disk gone"), "{error}");
    }

    #[tokio::test]
    async fn messages_decode_json_and_fall_back_to_the_raw_string() {
        assert_eq!(
            decode_message::<Value>(r#"{"a":1}"#.into()).unwrap(),
            json!({"a": 1})
        );
        assert_eq!(
            decode_message::<Value>("not json".into()).unwrap(),
            json!("not json")
        );
        assert_eq!(decode_message::<String>("plain".into()).unwrap(), "plain");
        assert!(decode_message::<u32>("nope".into()).is_err());
    }

    #[tokio::test]
    async fn a_local_stream_serializes_to_a_placeholder_and_deserializes_back() {
        let input = InputStream::from_bytes(&b"hi"[..]);
        let value = serde_json::to_value(&input).unwrap();
        let (token, direction) = placeholder_of(&value).expect("a placeholder");
        assert_eq!(direction, ChannelDirection::Read);
        assert!(peek(token).is_some());
        assert!(has_placeholder(&json!({ "body": value.clone() })));
        let back: InputStream = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back.read_all().await.unwrap(), b"hi");
        // claimed: a second receiver gets an error, not the stream
        assert!(serde_json::from_value::<InputStream>(value).is_err());
    }

    #[tokio::test]
    async fn a_received_stream_not_yet_used_serializes_to_its_ref() {
        let wire = json!({"channel_id": "c1", "access_key": "k1", "direction": "read", "x": 1});
        let input: InputStream = serde_json::from_value(wire).unwrap();
        assert_eq!(
            serde_json::to_value(&input).unwrap(),
            json!({"channel_id": "c1", "access_key": "k1", "direction": "read"})
        );
        // sent on: it has a reader elsewhere
        assert!(input.read_all().await.is_err());

        let output: OutputStream = serde_json::from_value(
            json!({"channel_id": "c2", "access_key": "k2", "direction": "write"}),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&output).unwrap(),
            json!({"channel_id": "c2", "access_key": "k2", "direction": "write"})
        );
        assert!(output.write(b"x").await.is_err());
    }

    async fn read_by(how: u8, mut input: InputStream) -> Result<Vec<u8>, Error> {
        match how {
            0 => {
                let chunks: Vec<Bytes> = (&mut input).try_collect().await?;
                Ok(chunks.concat())
            }
            1 => {
                let mut got = Vec::new();
                match input.read_to_end(&mut got).await {
                    Ok(_) => Ok(got),
                    Err(error) => Err(*error
                        .into_inner()
                        .and_then(|inner| inner.downcast::<Error>().ok())
                        .expect("an Error inside")),
                }
            }
            _ => input.read_all().await,
        }
    }

    #[tokio::test]
    async fn a_clone_is_another_reader_on_every_path() {
        // 0: `Stream`, 1: `AsyncRead`, 2: `read_all`
        for (first, second) in [
            (0, 1),
            (1, 0),
            (0, 2),
            (1, 2),
            (2, 0),
            (2, 1),
            (0, 0),
            (1, 1),
        ] {
            let input = InputStream::from_bytes(&b"abc"[..]);
            let other = input.clone();
            assert_eq!(read_by(first, input).await.unwrap(), b"abc");
            let error = read_by(second, other).await.unwrap_err();
            assert_eq!(
                error.code(),
                Some(crate::protocol::STREAM_IN_USE),
                "{first} {second}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn writes_after_close_or_abort_are_stream_closed() {
        for abort in [false, true] {
            let out = OutputStream::to_writer(tokio::io::sink());
            if abort {
                out.abort("stop").await.unwrap();
            } else {
                out.close().await.unwrap();
            }
            for error in [
                out.write(b"x").await.unwrap_err(),
                out.send_text("x").await.unwrap_err(),
            ] {
                assert_eq!(
                    error.code(),
                    Some(crate::protocol::STREAM_CLOSED),
                    "{abort}: {error}"
                );
            }
        }
    }

    #[tokio::test]
    async fn one_stream_twice_in_a_payload_is_in_use() {
        let raw = json!({"channel_id": "c8", "access_key": "k", "direction": "read"});
        let input = InputStream::from_bytes(&b"x"[..]);
        let output = OutputStream::to_writer(tokio::io::sink());
        let received: InputStream = serde_json::from_value(
            json!({"channel_id": "c9", "access_key": "k", "direction": "read"}),
        )
        .unwrap();
        for payload in [
            json!({ "a": input, "b": input }),
            json!([output, { "again": output }]),
            // its ref, then a placeholder: it was sent already
            json!({ "a": received, "b": received }),
            json!({ "a": raw, "b": [raw] }),
        ] {
            let error = check_sent_once(&payload).unwrap_err();
            assert_eq!(error.code(), Some(crate::protocol::STREAM_IN_USE));
            assert_eq!(
                error.to_string(),
                "a stream can be sent once: the same stream appears twice"
            );
            release(&payload);
        }
        let (a, b) = (
            InputStream::from_bytes(&b"y"[..]),
            InputStream::from_bytes(&b"z"[..]),
        );
        let fine = json!({ "a": a, "b": b, "read": raw, "write": {"channel_id": "c8", "access_key": "k", "direction": "write"} });
        assert!(check_sent_once(&fine).is_ok());
        release(&fine);
    }

    #[tokio::test]
    async fn a_stream_read_to_the_end_or_already_sent_is_in_use() {
        let code = |error: Error| error.code().map(str::to_string);
        let in_use = Some(crate::protocol::STREAM_IN_USE.to_string());
        let input = InputStream::from_bytes(&b"x"[..]);
        input.read_all().await.unwrap();
        assert_eq!(
            input.inner.take_source().err().map(code),
            Some(in_use.clone())
        );

        let received: InputStream = serde_json::from_value(
            json!({"channel_id": "c10", "access_key": "k", "direction": "read"}),
        )
        .unwrap();
        serde_json::to_value(&received).unwrap();
        assert_eq!(
            received.inner.take_source().err().map(code),
            Some(in_use.clone())
        );

        let output: OutputStream = serde_json::from_value(
            json!({"channel_id": "c11", "access_key": "k", "direction": "write"}),
        )
        .unwrap();
        serde_json::to_value(&output).unwrap();
        assert_eq!(code(output.inner.take_sink().unwrap_err()), in_use);
        assert_eq!(code(output.write(b"x").await.unwrap_err()), in_use);

        // A sink a pump still fills is not filled by another, nor sent again.
        let sink = OutputStream::to_writer(tokio::io::sink());
        sink.inner.take_sink().unwrap();
        assert_eq!(code(sink.inner.take_sink().unwrap_err()), in_use);
        let payload = json!({ "out": sink });
        assert_eq!(code(check_sent_once(&payload).unwrap_err()), in_use);
        release(&payload);
    }

    /// A raw ref twice is refused in a process that never made a
    /// placeholder. That flag is the process's, so the check runs in a
    /// process of its own: this test binary, running this test alone.
    #[test]
    fn a_raw_ref_twice_is_refused_without_placeholders() {
        const ALONE: &str = "III_SDK_TEST_NO_PLACEHOLDERS";
        if std::env::var_os(ALONE).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "streams::tests::a_raw_ref_twice_is_refused_without_placeholders",
                    "--quiet",
                ])
                .env(ALONE, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{status}");
            return;
        }
        assert!(!placeholders_used());
        let raw = json!({"channel_id": "c", "access_key": "k", "direction": "read"});
        let error = check_sent_once(&json!([raw, raw])).unwrap_err();
        assert_eq!(error.code(), Some(crate::protocol::STREAM_IN_USE));
    }

    /// A ref with the channel id of a tracked stream and another access key
    /// is not that stream: it deserializes to a stream of its own, and
    /// passing it on leaves the tracked one alone.
    #[tokio::test]
    async fn a_tracked_stream_needs_its_access_key() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let id = format!("tracked-{}", new_token());
        let end = |direction: &str, key: &str| json!({"channel_id": id, "access_key": key, "direction": direction});
        let guard = StreamGuard::new(false);
        guard.track_input(
            &iii,
            &json!({ "in": end("read", "the-key"), "out": end("write", "the-key") }),
        );
        let input = |key| serde_json::from_value::<InputStream>(end("read", key)).unwrap();
        let output = |key| serde_json::from_value::<OutputStream>(end("write", key)).unwrap();
        let (tracked_in, tracked_out) = (input("the-key"), output("the-key"));
        assert!(Arc::ptr_eq(&tracked_in.inner, &input("the-key").inner));
        assert!(Arc::ptr_eq(&tracked_out.inner, &output("the-key").inner));
        assert!(!Arc::ptr_eq(&tracked_in.inner, &input("forged").inner));
        assert!(!Arc::ptr_eq(&tracked_out.inner, &output("forged").inner));
        mark_transferred(&json!([end("read", "forged"), end("write", "forged")]));
        assert_eq!(tracked_in.inner.describe(), "unread");
        assert!(!tracked_out.inner.forwarded());
        guard.settle(&Err(Error::Handler("done".into())));
    }

    /// Between the lookup and the mark, the sender can drop its stream: the
    /// lookup keeps nothing alive, and a ref found twice is one stream.
    #[tokio::test]
    async fn a_ref_passed_on_keeps_no_stream_alive() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let id = format!("passed-{}", new_token());
        let end =
            |direction: &str| json!({"channel_id": id, "access_key": "k", "direction": direction});
        let payload = json!([end("read"), end("write")]);
        let guard = StreamGuard::new(false);
        guard.track_input(&iii, &payload);
        let input: InputStream = serde_json::from_value(end("read")).unwrap();
        let output: OutputStream = serde_json::from_value(end("write")).unwrap();
        let (read, write) = (Arc::downgrade(&input.inner), Arc::downgrade(&output.inner));
        PassedOn::of(&json!([payload, payload])).transfer();
        assert_eq!(input.inner.describe(), "forwarded");
        assert_eq!(output.inner.describe(), "forwarded");

        let passed_on = PassedOn::of(&payload);
        guard.settle(&Err(Error::Handler("done".into())));
        drop((input, output));
        assert!(read.upgrade().is_none() && write.upgrade().is_none());
        passed_on.transfer();
    }

    #[tokio::test]
    async fn an_in_process_receiver_ends_its_handle_on_its_own() {
        let handle_of = |target: &OutputStream| -> OutputStream {
            serde_json::from_value(serde_json::to_value(target).unwrap()).unwrap()
        };
        // Used, kept open and dropped unfinished: the target aborts.
        let target = OutputStream::to_writer(tokio::io::sink());
        let handle = handle_of(&target);
        handle.keep_open();
        handle.write(b"x").await.unwrap();
        drop(handle);
        assert_eq!(
            target.inner.finished().await,
            Outcome::Aborted("dropped without close".into())
        );
        // Dropped unused: released for the call to decide, not ended.
        let target = OutputStream::to_writer(tokio::io::sink());
        drop(handle_of(&target));
        assert_eq!(target.inner.settled().await, None);
        assert!(target.inner.state.lock_or_recover().outcome.is_none());
        // Closed: the target closes.
        let (writer, mut reader) = tokio::io::duplex(64);
        let target = OutputStream::to_writer(writer);
        let handle = handle_of(&target);
        handle.write(b"ok").await.unwrap();
        handle.close().await.unwrap();
        assert_eq!(target.inner.finished().await, Outcome::Closed);
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"ok");
    }

    #[test]
    fn a_result_with_a_stream_to_write_is_not_waited_for() {
        let write = json!({"channel_id": "c", "access_key": "k", "direction": "write"});
        let read = json!({"channel_id": "c", "access_key": "k", "direction": "read"});
        assert!(has_write_stream(&json!({ "out": [write] })));
        assert!(!has_write_stream(&json!({ "body": read, "n": 1 })));
        assert!(!has_write_stream(&Value::Null));
    }

    /// `from_ref` opens what deserializing the ref gives: a write ref and a
    /// placeholder already received fail, a placeholder of this process is
    /// its stream.
    #[tokio::test]
    async fn from_ref_opens_what_deserializing_gives() {
        let iii = IIIClient::new("ws://127.0.0.1:0");
        let of = |value: Value| serde_json::from_value::<StreamChannelRef>(value).unwrap();
        let write = of(json!({"channel_id": "c", "access_key": "k", "direction": "write"}));
        let error = InputStream::from_ref(write, &iii).unwrap_err();
        assert!(matches!(error, Error::Runtime(_)), "{error:?}");
        assert!(
            error
                .to_string()
                .contains("a \"write\" ref is an OutputStream"),
            "{error}"
        );
        let placeholder = of(serde_json::to_value(InputStream::from_bytes(&b"here"[..])).unwrap());
        let local = InputStream::from_ref(placeholder.clone(), &iii).unwrap();
        assert_eq!(local.read_all().await.unwrap(), b"here");
        let error = InputStream::from_ref(placeholder, &iii).unwrap_err();
        assert!(error.to_string().contains("no longer available"), "{error}");
    }

    #[test]
    fn the_wrong_direction_does_not_deserialize() {
        let read = json!({"channel_id": "c", "access_key": "k", "direction": "read"});
        let write = json!({"channel_id": "c", "access_key": "k", "direction": "write"});
        assert!(serde_json::from_value::<OutputStream>(read).is_err());
        assert!(serde_json::from_value::<InputStream>(write).is_err());
    }

    #[tokio::test]
    async fn a_local_sink_gets_the_bytes_and_ends_once() {
        let (writer, mut reader) = tokio::io::duplex(1024);
        let out = OutputStream::to_writer(writer);
        out.write(b"pdf").await.unwrap();
        out.send(&json!({"ignored": true})).await.unwrap();
        out.close().await.unwrap();
        out.close().await.unwrap();
        out.abort("late").await.unwrap();
        assert!(out.write(b"more").await.is_err());
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"pdf");
        assert_eq!(out.inner.finished().await, Outcome::Closed);
    }

    #[tokio::test]
    async fn a_used_sink_dropped_without_close_aborts() {
        let (writer, _reader) = tokio::io::duplex(1024);
        let out = OutputStream::to_writer(writer);
        out.write(b"x").await.unwrap();
        let mut done = out.inner.done.subscribe();
        drop(out);
        let outcome = done.wait_for(Option::is_some).await.unwrap().clone();
        assert_eq!(
            outcome,
            Some(Outcome::Aborted("dropped without close".into()))
        );
    }

    #[tokio::test]
    async fn the_guard_ends_an_untouched_output_by_the_kind_of_invocation() {
        let ok_value = Ok(Payload::Tree(json!({ "body": "buffered" })));
        let ok_null = Ok(Payload::Tree(Value::Null));
        let ok_null_text = Ok(Payload::Text("null".into()));
        let failed = Err(Error::Handler("x".into()));
        // (activation, result, the guard ends it)
        for (activation, result, ends) in [
            (false, &ok_value, true),
            (false, &ok_null, true),
            (false, &failed, false),
            (true, &ok_value, false),
            (true, &ok_null, true),
            (true, &ok_null_text, true),
            (true, &failed, false),
        ] {
            let out = OutputStream::to_writer(tokio::io::sink());
            let settled = out.inner.settle(result, activation);
            assert_eq!(settled.is_some(), ends, "{activation} {result:?}");
        }
        // A used one is closed on success and aborted on failure, either way.
        for activation in [false, true] {
            let out = OutputStream::to_writer(tokio::io::sink());
            out.write(b"x").await.unwrap();
            out.inner.settle(&failed, activation).unwrap().await;
            assert_eq!(
                out.inner.finished().await,
                Outcome::Aborted("handler error: x".into())
            );
            let out = OutputStream::to_writer(tokio::io::sink());
            out.write(b"x").await.unwrap();
            out.inner.settle(&ok_value, activation).unwrap().await;
            assert_eq!(out.inner.finished().await, Outcome::Closed);
        }
    }

    #[test]
    fn observed_refs_become_stream_info_only_for_an_engine_envelope() {
        let r = json!({"channel_id": "c", "access_key": "k", "direction": "read"});
        let activation = Activation {
            observer_id: "o".into(),
            activation_id: Some("a".into()),
        };
        let mut observed = json!({
            "observer_id": "o", "activation_id": "a",
            "input": { "body": r.clone(), "list": [r.clone()] }, "output": r.clone(),
            "metadata": { "kept": r.clone() },
        });
        rewrite_observed(&mut observed, &activation);
        let info = json!({"stream": true, "direction": "read", "id": "c"});
        assert_eq!(observed["input"]["body"], info);
        assert_eq!(observed["input"]["list"][0], info);
        assert_eq!(observed["output"], info);
        assert_eq!(observed["metadata"]["kept"], r);
        let parsed: StreamInfo = serde_json::from_value(info).unwrap();
        assert_eq!(parsed.direction, ChannelDirection::Read);

        // A call through an observer: the caller's payload never matches.
        let mut through = json!({ "observer_id": "o", "input": r.clone() });
        rewrite_observed(&mut through, &activation);
        assert_eq!(through["input"], r);
    }

    #[test]
    fn the_schema_is_the_ref_object_marked_as_a_stream() {
        let schema = crate::iii::json_schema_for::<InputStream>().unwrap();
        assert_eq!(schema["title"], "InputStream");
        assert_eq!(schema["properties"]["direction"]["const"], "read");
        assert_eq!(schema["x-iii-stream"], "read");
        let schema = crate::iii::json_schema_for::<OutputStream>().unwrap();
        assert_eq!(schema["properties"]["direction"]["const"], "write");
    }

    #[test]
    fn enqueue_sees_refs_and_placeholders() {
        assert!(!contains_stream(&json!({"a": [1, {"b": "c"}]})));
        assert!(contains_stream(
            &json!({"a": [{"channel_id": "c", "access_key": "k", "direction": "write"}]})
        ));
        let value = serde_json::to_value(InputStream::from_bytes(&b""[..])).unwrap();
        assert!(contains_stream(&json!({ "x": value })));
        release(&json!({ "x": value }));
    }

    /// A source of `head`, then nothing more, ever: a read past it waits.
    fn stalled(head: Vec<Frame>) -> InputStream {
        let frames = futures_util::stream::iter(head.into_iter().map(Ok))
            .chain(futures_util::stream::pending());
        InputStream::from_frames(Box::pin(frames))
    }

    fn assert_closed(error: &Error, message: &str, what: &str) {
        assert_eq!(
            error.code(),
            Some(crate::protocol::STREAM_CLOSED),
            "{what}: {error:?}"
        );
        assert_eq!(error.to_string(), message, "{what}");
    }

    fn io_inner(error: io::Error) -> Error {
        *error
            .into_inner()
            .and_then(|inner| inner.downcast::<Error>().ok())
            .expect("an Error inside")
    }

    /// A cancel never reads as the end of the stream: on every read path,
    /// the next read, the one after, and a read in flight fail with
    /// `STREAM_CLOSED`.
    #[tokio::test]
    async fn a_cancelled_stream_fails_every_later_read_with_stream_closed() {
        const CANCELLED: &str = "the stream was cancelled";
        let bytes = || stalled(vec![Frame::Binary(Bytes::from_static(b"a\n"))]);
        let text = || stalled(vec![Frame::Text("1".into())]);

        let mut input = bytes();
        input.next().await.unwrap().unwrap();
        input.cancel().await;
        for _ in 0..2 {
            assert_closed(
                &input.next().await.unwrap().unwrap_err(),
                CANCELLED,
                "Stream",
            );
        }

        let mut input = bytes();
        let mut buf = [0u8; 2];
        input.read_exact(&mut buf).await.unwrap();
        input.cancel().await;
        for _ in 0..2 {
            let error = io_inner(input.read(&mut buf).await.unwrap_err());
            assert_closed(&error, CANCELLED, "AsyncRead");
        }

        let input = bytes();
        let mut lines = input.lines();
        assert_eq!(lines.next().await.unwrap().unwrap(), "a");
        input.cancel().await;
        assert_closed(
            &lines.next().await.unwrap().unwrap_err(),
            CANCELLED,
            "lines",
        );

        let input = text();
        let mut messages = input.messages::<Value>();
        assert_eq!(messages.next().await.unwrap().unwrap(), json!(1));
        input.cancel().await;
        assert_closed(
            &messages.next().await.unwrap().unwrap_err(),
            CANCELLED,
            "messages",
        );

        let input = text();
        let mut frames = input.frames();
        frames.next().await.unwrap().unwrap();
        input.cancel().await;
        assert_closed(
            &frames.next().await.unwrap().unwrap_err(),
            CANCELLED,
            "frames",
        );

        // In flight when the stream is cancelled.
        for as_text in [false, true] {
            let input = bytes();
            let reading = tokio::spawn({
                let input = input.clone();
                async move {
                    if as_text {
                        input.text().await.map(|_| ())
                    } else {
                        input.read_all().await.map(|_| ())
                    }
                }
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            input.cancel().await;
            let error = reading.await.unwrap().unwrap_err();
            assert_closed(&error, CANCELLED, "read_all/text in flight");
        }

        // Cancelled before any read; a later reader of a cancelled stream.
        let input = bytes();
        input.cancel().await;
        assert_closed(
            &input.read_all().await.unwrap_err(),
            CANCELLED,
            "never read",
        );
        assert_closed(
            &input.read_all().await.unwrap_err(),
            CANCELLED,
            "a second reader",
        );
        // A cancelled stream cannot be sent on.
        assert_closed(
            &input.inner.take_source().err().unwrap(),
            CANCELLED,
            "sent on",
        );
    }

    /// A stream read to its end still ends after a cancel.
    #[tokio::test]
    async fn a_stream_read_to_the_end_still_ends_after_a_cancel() {
        let mut input = InputStream::from_bytes(&b"ab"[..]);
        assert_eq!(input.next().await.unwrap().unwrap(), &b"ab"[..]);
        assert!(input.next().await.is_none());
        input.cancel().await;
        assert!(input.next().await.is_none());
    }

    /// The guard cancels a partly read input when its handler returns: a
    /// read in flight then, and every later one, fails and says why.
    #[tokio::test]
    async fn the_guard_cancel_fails_a_read_in_flight_and_names_the_handler() {
        const GUARD: &str =
            "the stream was cancelled when its handler returned: read it before returning";
        let guard = StreamGuard::new(false);
        let mut input = stalled(vec![Frame::Binary(Bytes::from_static(b"a"))]);
        guard.track(Tracked::Input(input.inner.clone()));
        input.next().await.unwrap().unwrap();
        let reading = tokio::spawn(async move {
            let in_flight = input.next().await;
            let later = input.next().await;
            (in_flight, later)
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        guard.settle(&Ok(Payload::Tree(Value::Null)));
        let (in_flight, later) = reading.await.unwrap();
        assert_closed(&in_flight.unwrap().unwrap_err(), GUARD, "in flight");
        assert_closed(&later.unwrap().unwrap_err(), GUARD, "later");
    }

    /// A byte sink whose writes fail.
    struct Broken;

    impl AsyncWrite for Broken {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::other("the disk went away")))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A sink that fails names its failure: what pumps into it returns that,
    /// and the sink is aborted with it.
    #[tokio::test]
    async fn a_failing_sink_names_its_failure() {
        let sink = OutputStream::to_writer(Broken);
        let frames: FrameStream = Box::pin(futures_util::stream::iter([Ok(Frame::Binary(
            Bytes::from_static(b"x"),
        ))]));
        let error = pump(frames, sink.inner.clone(), None).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the sink failed: the disk went away"),
            "{error}"
        );
        assert_eq!(
            sink.inner.finished().await,
            Outcome::Aborted("the sink failed: the disk went away".into())
        );
    }

    #[test]
    fn a_report_carries_stream_info_for_a_local_stream() {
        let value = serde_json::to_value(InputStream::from_bytes(&b"x"[..])).unwrap();
        let report = report_form(&json!({ "body": value.clone() })).unwrap();
        assert_eq!(report["body"]["stream"], true);
        assert_eq!(report["body"]["id"], value["channel_id"]);
        assert!(!has_placeholder(&report));
        release(&value);
    }
}
