//! The one error type every exported call returns.

use iii_sdk::Error;

/// A failed call, read, write or handler.
///
/// The text is `detail`, not `message`: Kotlin's `Throwable.message` already
/// takes that name.
///
/// `code` is the wire code where the engine or the SDK gives one
/// (`TIMEOUT`, `function_not_found`, `STREAM_CLOSED`, a handler's own code),
/// so callers can match on it the way the other SDKs' callers do.
#[derive(Debug, Clone, thiserror::Error, uniffi::Error)]
pub enum IiiError {
    /// The function failed: the engine's error, the code another worker's
    /// handler answered with, or `TIMEOUT`. A handler returns this to answer
    /// with a code of its own instead of `invocation_failed`.
    #[error("{code}: {detail}")]
    Remote {
        code: String,
        detail: String,
        stacktrace: Option<String>,
    },
    /// The worker is not connected to the engine.
    #[error("iii is not connected")]
    NotConnected,
    /// A stream failed: `STREAM_ABORTED`, `STREAM_CLOSED`, `STREAM_IN_USE`
    /// or `STREAM_NOT_ALLOWED`.
    #[error("{code}: {detail}")]
    Stream { code: String, detail: String },
    /// The engine refused this worker for good (its name is taken in the
    /// namespace, or the namespace is not allowed). The worker does not
    /// reconnect.
    #[error("registration rejected ({code}) in namespace '{namespace}'")]
    RegistrationRejected {
        code: String,
        namespace: String,
        /// The name refused, for a worker-name conflict.
        worker_name: Option<String>,
        /// The function refused, for a function conflict.
        function_id: Option<String>,
        /// The worker that holds the name or function, when one does.
        owner_worker_id: String,
    },
    /// A payload, result or ref that is not valid JSON, or not the JSON
    /// expected.
    #[error("invalid JSON: {detail}")]
    Json { detail: String },
    /// Anything else: a socket or runtime failure.
    #[error("{detail}")]
    Other { detail: String },
}

impl From<Error> for IiiError {
    fn from(error: Error) -> Self {
        match error {
            Error::Remote {
                code,
                message,
                stacktrace,
            } => IiiError::Remote {
                code,
                detail: message,
                stacktrace,
            },
            Error::Timeout => IiiError::Remote {
                code: "TIMEOUT".into(),
                detail: Error::Timeout.to_string(),
                stacktrace: None,
            },
            Error::NotConnected => IiiError::NotConnected,
            // The stream errors keep their bare text, so one passed back
            // through a handler reads the same, not "stream aborted: stream
            // aborted: ...".
            Error::StreamAborted { reason } => IiiError::Stream {
                code: iii_sdk::protocol::STREAM_ABORTED.into(),
                detail: reason,
            },
            Error::StreamNotAllowed(detail) => IiiError::Stream {
                code: iii_sdk::protocol::STREAM_NOT_ALLOWED.into(),
                detail,
            },
            Error::StreamClosed(detail) => IiiError::Stream {
                code: iii_sdk::protocol::STREAM_CLOSED.into(),
                detail,
            },
            Error::StreamInUse(detail) => IiiError::Stream {
                code: iii_sdk::protocol::STREAM_IN_USE.into(),
                detail,
            },
            Error::RegistrationRejected {
                code,
                namespace,
                worker_name,
                function_id,
                owner_worker_id,
            } => IiiError::RegistrationRejected {
                code,
                namespace,
                worker_name,
                function_id,
                owner_worker_id,
            },
            Error::Serde(detail) => IiiError::Json { detail },
            other => IiiError::Other {
                detail: other.to_string(),
            },
        }
    }
}

impl From<IiiError> for Error {
    /// A handler's error as the SDK answers it: `Remote` and stream errors
    /// keep their code, anything else is `invocation_failed`.
    fn from(error: IiiError) -> Self {
        match error {
            IiiError::Remote {
                code,
                detail: message,
                stacktrace,
            } => Error::Remote {
                code,
                message,
                stacktrace,
            },
            IiiError::Stream {
                code,
                detail: message,
            } => match code.as_str() {
                iii_sdk::protocol::STREAM_ABORTED => Error::StreamAborted { reason: message },
                iii_sdk::protocol::STREAM_CLOSED => Error::StreamClosed(message),
                iii_sdk::protocol::STREAM_IN_USE => Error::StreamInUse(message),
                iii_sdk::protocol::STREAM_NOT_ALLOWED => Error::StreamNotAllowed(message),
                _ => Error::Remote {
                    code,
                    message,
                    stacktrace: None,
                },
            },
            IiiError::NotConnected => Error::NotConnected,
            other => Error::Handler(other.to_string()),
        }
    }
}

impl From<serde_json::Error> for IiiError {
    fn from(error: serde_json::Error) -> Self {
        IiiError::Json {
            detail: error.to_string(),
        }
    }
}

impl From<uniffi::UnexpectedUniFFICallbackError> for IiiError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        IiiError::Other {
            detail: error.reason,
        }
    }
}

/// Parses a JSON text from the foreign side.
pub(crate) fn parse(json: &str) -> Result<serde_json::Value, IiiError> {
    Ok(serde_json::from_str(json)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_error_passed_back_keeps_its_text() {
        let first = IiiError::from(Error::StreamAborted {
            reason: "writer left".into(),
        });
        let again = IiiError::from(Error::from(first.clone()));
        assert_eq!(first.to_string(), "STREAM_ABORTED: writer left");
        assert_eq!(again.to_string(), first.to_string());
    }

    #[test]
    fn a_handlers_code_survives_the_round_trip() {
        let error = Error::from(IiiError::Remote {
            code: "OUT_OF_STOCK".into(),
            detail: "none left".into(),
            stacktrace: None,
        });
        assert_eq!(error.code(), Some("OUT_OF_STOCK"));
    }
}
