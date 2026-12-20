//! Observers: when a function runs, run another. Subscribing to an event is
//! observing the function that emits it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use iii_sdk::{Capture, ObserverOptions as SdkObserverOptions, Source, Target};

use crate::error::{IiiError, parse};

/// What is observed: a function, and which of its calls reach the target.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ObserveSource {
    /// The observed function.
    pub function_id: String,
    /// Its namespace. Absent: this worker's.
    #[uniffi(default)]
    pub namespace: Option<String>,
    /// JSON args for the function's host, checked against its `args_format`.
    #[uniffi(default)]
    pub args: Option<String>,
    /// JSON filters: which calls reach the target, such as
    /// `{"input.topic": {"$eq": "orders"}}`. Absent: every call.
    #[uniffi(default)]
    pub filters: Option<String>,
    /// What the target's payload carries, and with it which outcomes fire it:
    /// `input`, `output`, `error`, `caller`, `metadata`. Absent:
    /// `input`, `output`, `caller`.
    #[uniffi(default)]
    pub capture: Option<Vec<String>>,
}

/// The observer's policy.
#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct ObserveOptions {
    /// The observer's id, stable across restarts so a restarted worker takes
    /// its observer back. Absent: a new UUID.
    #[uniffi(default)]
    pub id: Option<String>,
    /// The namespace of the target. Absent: this worker's.
    #[uniffi(default)]
    pub target_namespace: Option<String>,
    /// JSON metadata the target receives with every activation.
    #[uniffi(default)]
    pub metadata: Option<String>,
    /// Dispose the observer after this many activations.
    #[uniffi(default)]
    pub max_fires: Option<u64>,
    /// Duration from creation on the engine, excluding any wait to connect.
    #[uniffi(default)]
    pub expires_in_ms: Option<u64>,
    /// Activations at once.
    #[uniffi(default)]
    pub max_in_flight: Option<u32>,
}

/// An observer's lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ObserverState {
    /// Waiting for the function's host or the target.
    Pending,
    /// Delivering.
    Active,
    /// The observing worker or the target is away for now.
    Suspended,
    /// Rejected; see the reason.
    Error,
    /// Gone for good.
    Disposed,
    /// A state this SDK does not know, as the engine spelled it.
    Unknown { value: String },
}

impl From<&iii_sdk::ObserverState> for ObserverState {
    fn from(state: &iii_sdk::ObserverState) -> Self {
        use iii_sdk::ObserverState as S;
        match state {
            S::Pending => Self::Pending,
            S::Active => Self::Active,
            S::Suspended => Self::Suspended,
            S::Error => Self::Error,
            S::Disposed => Self::Disposed,
            S::Unknown(value) => Self::Unknown {
                value: value.clone(),
            },
        }
    }
}

/// Why an observer is in its state.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ObserverReason {
    pub code: String,
    pub message: String,
}

/// Told about every state change of an observer.
#[uniffi::export(with_foreign)]
pub trait ObserverStateListener: Send + Sync {
    fn on_state_change(&self, state: ObserverState, reason: Option<ObserverReason>);
}

/// A listener added with `Observer.onStateChange`. It stays until
/// `unsubscribe` is called (releasing this object does not stop it).
#[derive(uniffi::Object)]
pub struct ObserverSubscription {
    listener: Mutex<Option<iii_sdk::StateListener>>,
}

#[uniffi::export]
impl ObserverSubscription {
    /// Stops the listener.
    pub fn unsubscribe(&self) {
        if let Some(listener) = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            listener.unsubscribe();
        }
    }
}

/// One observer this worker created. It stays until disposed, and is
/// replayed when the worker reconnects.
#[derive(uniffi::Object)]
pub struct Observer {
    handle: iii_sdk::ObserverHandle,
}

#[uniffi::export(async_runtime = "tokio")]
impl Observer {
    /// The observer's id.
    pub fn id(&self) -> String {
        self.handle.id().to_string()
    }

    /// Its current state.
    pub fn state(&self) -> ObserverState {
        (&self.handle.state()).into()
    }

    /// Why it is in its state, when the engine said.
    pub fn reason(&self) -> Option<ObserverReason> {
        self.handle.reason().map(|reason| ObserverReason {
            code: reason.code,
            message: reason.message,
        })
    }

    /// The last fire count reported by the engine. It can lag behind activations.
    pub fn fires(&self) -> u64 {
        self.handle.fires()
    }

    /// Returns once the observer is active. Fails with the reason's code when
    /// it ends in `error` or `disposed`; waits through `pending` and
    /// `suspended`.
    pub async fn ready(&self) -> Result<(), IiiError> {
        Ok(self.handle.ready().await?)
    }

    /// Calls `listener` on every state change, on a thread of the SDK's own,
    /// until the returned subscription is unsubscribed.
    pub fn on_state_change(
        &self,
        listener: Arc<dyn ObserverStateListener>,
    ) -> Arc<ObserverSubscription> {
        let listener = self.handle.on_state_change(move |state, reason| {
            listener.on_state_change(
                state.into(),
                reason.map(|reason| ObserverReason {
                    code: reason.code.clone(),
                    message: reason.message.clone(),
                }),
            );
        });
        Arc::new(ObserverSubscription {
            listener: Mutex::new(Some(listener)),
        })
    }

    /// Removes the observer.
    pub async fn dispose(&self) -> Result<(), IiiError> {
        Ok(self.handle.dispose().await?)
    }
}

pub(crate) fn observe(
    client: &iii_sdk::IIIClient,
    source: ObserveSource,
    target_function_id: String,
    options: ObserveOptions,
) -> Result<Arc<Observer>, IiiError> {
    let mut sdk_source = Source::function(source.function_id);
    if let Some(namespace) = source.namespace {
        sdk_source = sdk_source.namespace(namespace);
    }
    if let Some(args) = source.args {
        sdk_source = sdk_source.args(parse(&args)?);
    }
    if let Some(filters) = source.filters {
        sdk_source = sdk_source.filters(parse(&filters)?);
    }
    if let Some(capture) = source.capture {
        sdk_source = sdk_source.capture(capture.iter().map(|c| Capture::from(c.as_str())));
    }

    let mut target = Target::function(target_function_id);
    if let Some(namespace) = options.target_namespace {
        target = target.namespace(namespace);
    }

    let mut sdk_options = SdkObserverOptions::default();
    if let Some(id) = options.id {
        sdk_options = sdk_options.id(id);
    }
    if let Some(metadata) = options.metadata {
        sdk_options = sdk_options.metadata(parse(&metadata)?);
    }
    if let Some(max_fires) = options.max_fires {
        sdk_options = sdk_options.max_fires(max_fires);
    }
    if let Some(expires_in_ms) = options.expires_in_ms {
        sdk_options = sdk_options.expires_in(Duration::from_millis(expires_in_ms));
    }
    if let Some(max_in_flight) = options.max_in_flight {
        sdk_options = sdk_options.max_in_flight(max_in_flight);
    }

    Ok(Arc::new(Observer {
        handle: client.observe_with(sdk_source, target, sdk_options),
    }))
}
