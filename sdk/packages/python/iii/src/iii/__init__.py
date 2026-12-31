"""III SDK for Python."""

from iii_helpers.queue import EnqueueResult

from ._fn import fn
from .errors import (
    InvocationError,
    ObserveRejection,
    RegistrationRejectedError,
    StreamAbortedError,
    StreamClosedError,
    StreamInUseError,
)
from .iii import CallAction, TriggerAction, register_worker
from .iii_constants import (
    DEFAULT_ENGINE_URL,
    ConnectionStateCallback,
    FxEffects,
    FxGrant,
    FxOptions,
    FxTier,
    FxTierGrade,
    IIIConnectionState,
    InitOptions,
    TelemetryOptions,
)
from .iii_types import (
    CallActionEnqueue,
    CallActionVoid,
    CallRequest,
    MiddlewareFunctionInput,
    TriggerActionEnqueue,
    TriggerActionVoid,
)
from .invocation_context import InvocationContext, current_client, current_invocation
from .observable import Observer
from .observe_types import (
    AddedHook,
    Call,
    Caller,
    Capture,
    DeliverHook,
    Filter,
    Key,
    MatchHook,
    MatchKeys,
    MatchPredicate,
    Observed,
    ObserverAgent,
    ObserverOptions,
    ObserverState,
    ObserveSource,
    ObservingWorker,
    RemovedHook,
    Target,
)
from .observer_handle import ObserverHandle
from .payload_function_ref import PayloadFunctionRef
from .stream import IStream
from .streams import InputStream, OutputStream, Pipe, StreamInfo
from .types import (
    IIIClient,
    StreamRequest,
    StreamResponse,
)

__all__ = [
    # Errors
    "InvocationError",
    "ObserveRejection",
    "RegistrationRejectedError",
    "StreamAbortedError",
    "StreamClosedError",
    "StreamInUseError",
    # Core
    "CallAction",
    "ConnectionStateCallback",
    "DEFAULT_ENGINE_URL",
    "fn",
    "FxEffects",
    "FxGrant",
    "FxOptions",
    "FxTier",
    "FxTierGrade",
    "IIIConnectionState",
    "InitOptions",
    "register_worker",
    "TelemetryOptions",
    "TriggerAction",
    # RBAC types
    "MiddlewareFunctionInput",
    # Message types
    "CallActionEnqueue",
    "CallActionVoid",
    "CallRequest",
    "TriggerActionEnqueue",
    "TriggerActionVoid",
    # Queue
    "EnqueueResult",
    # Types
    "IIIClient",
    "PayloadFunctionRef",
    "StreamRequest",
    "StreamResponse",
    # Streams
    "InputStream",
    "OutputStream",
    "Pipe",
    "StreamInfo",
    # Stream (iii-stream, deprecated)
    "IStream",
    # Observe
    "AddedHook",
    "Call",
    "Caller",
    "Capture",
    "current_client",
    "current_invocation",
    "DeliverHook",
    "Filter",
    "InvocationContext",
    "Key",
    "MatchHook",
    "MatchKeys",
    "MatchPredicate",
    "Observed",
    "Observer",
    "ObserverAgent",
    "ObserverHandle",
    "ObserverOptions",
    "ObserverState",
    "ObserveSource",
    "ObservingWorker",
    "RemovedHook",
    "Target",
]
