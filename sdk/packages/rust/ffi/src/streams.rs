//! Streams of binary and text frames: the read and write ends of an engine
//! pipe. A payload carries a stream as its ref, a small JSON object; these
//! objects are the ends the ref stands for.

use std::sync::Arc;

use futures_util::stream::{BoxStream, StreamExt};
use iii_sdk::protocol::ChannelItem;
use tokio::sync::Mutex;

use crate::error::IiiError;

/// One frame of a stream.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum StreamFrame {
    /// Bytes, as written with `write`.
    Binary { data: Vec<u8> },
    /// A text message, as written with `writeText`.
    Text { text: String },
}

impl From<ChannelItem> for StreamFrame {
    fn from(item: ChannelItem) -> Self {
        match item {
            ChannelItem::Binary(data) => StreamFrame::Binary { data },
            ChannelItem::Text(text) => StreamFrame::Text { text },
        }
    }
}

/// The read end of a stream. A stream has one reader: read it once.
#[derive(uniffi::Object)]
pub struct StreamReader {
    inner: iii_sdk::InputStream,
    frames: Mutex<Option<BoxStream<'static, Result<ChannelItem, iii_sdk::Error>>>>,
}

impl StreamReader {
    pub(crate) fn new(inner: iii_sdk::InputStream) -> Arc<Self> {
        Arc::new(Self {
            inner,
            frames: Mutex::new(None),
        })
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl StreamReader {
    /// The next frame, or `nil`/`null` once the stream ended. Fails with
    /// `STREAM_ABORTED` when the writer aborted or went away; after a
    /// failure the stream is over and `next` returns `nil`/`null`.
    pub async fn next(&self) -> Result<Option<StreamFrame>, IiiError> {
        let mut frames = self.frames.lock().await;
        let frames = frames.get_or_insert_with(|| self.inner.frames().boxed());
        match frames.next().await {
            Some(Ok(item)) => Ok(Some(item.into())),
            Some(Err(error)) => Err(error.into()),
            None => Ok(None),
        }
    }

    /// Every byte of the stream's binary frames, read to the end (text
    /// frames are skipped: read them with `next`). It reads the stream from
    /// the start, so it cannot follow a `next`: that fails with
    /// `STREAM_IN_USE`.
    pub async fn read_all(&self) -> Result<Vec<u8>, IiiError> {
        Ok(self.inner.read_all().await?)
    }

    /// Stops reading. The engine then closes the writer.
    pub async fn cancel(&self) {
        self.inner.cancel().await;
    }

    /// The JSON ref of this end, to put in a call's payload or a handler's
    /// result. Call this once and leave reading to the receiving worker.
    /// Calling it again can return a local placeholder, but you cannot
    /// send the same end twice.
    pub fn to_json(&self) -> Result<String, IiiError> {
        Ok(serde_json::to_string(&self.inner)?)
    }
}

/// The write end of a stream.
#[derive(uniffi::Object)]
pub struct StreamWriter {
    inner: iii_sdk::OutputStream,
}

impl StreamWriter {
    pub(crate) fn new(inner: iii_sdk::OutputStream) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl StreamWriter {
    /// Writes one binary frame.
    pub async fn write(&self, data: Vec<u8>) -> Result<(), IiiError> {
        Ok(self.inner.write(&data).await?)
    }

    /// Writes one text frame.
    pub async fn write_text(&self, text: String) -> Result<(), IiiError> {
        Ok(self.inner.send_text(&text).await?)
    }

    /// Ends the stream: the reader gets everything written, then its end.
    /// (`finish`, not `close`: Kotlin's `AutoCloseable.close` frees the
    /// object itself.)
    pub async fn finish(&self) -> Result<(), IiiError> {
        Ok(self.inner.close().await?)
    }

    /// Keeps a write end this handler received open after the handler
    /// returns, for a task that goes on writing; without it the SDK closes
    /// the stream when the handler returns. Call it before returning.
    pub fn keep_open(&self) {
        self.inner.keep_open();
    }

    /// Ends the stream with an error: the reader fails with
    /// `STREAM_ABORTED` after the frames already written.
    pub async fn abort(&self, reason: String) -> Result<(), IiiError> {
        Ok(self.inner.abort(reason).await?)
    }

    /// The JSON ref of this end, to put in a call's payload. The worker that
    /// receives it takes over writing. Call this once and do not write to
    /// this end afterwards. Calling it again can return a local placeholder,
    /// but you cannot send the same end twice.
    pub fn to_json(&self) -> Result<String, IiiError> {
        Ok(serde_json::to_string(&self.inner)?)
    }
}

/// Both ends of a pipe from the engine: send one end's ref in a call and use
/// the other here.
#[derive(uniffi::Object)]
pub struct StreamPipe {
    input: Arc<StreamReader>,
    output: Arc<StreamWriter>,
}

impl StreamPipe {
    pub(crate) fn new(pipe: iii_sdk::Pipe) -> Arc<Self> {
        Arc::new(Self {
            input: StreamReader::new(pipe.input),
            output: StreamWriter::new(pipe.output),
        })
    }
}

#[uniffi::export]
impl StreamPipe {
    /// The read end.
    pub fn input(&self) -> Arc<StreamReader> {
        self.input.clone()
    }

    /// The write end.
    pub fn output(&self) -> Arc<StreamWriter> {
        self.output.clone()
    }
}
