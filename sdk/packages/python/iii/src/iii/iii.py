"""III SDK implementation for WebSocket communication with the III Engine."""

import asyncio
import base64
import concurrent.futures
import contextvars
import copy
import functools
import inspect
import itertools
import json
import logging
import os
import platform
import random
import threading
import time
import traceback
import uuid
import warnings
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from functools import partial
from importlib.metadata import version
from typing import Any, Awaitable, Callable, Coroutine, NoReturn, TypeVar, cast, overload

import websockets
from iii_helpers.http import HttpInvocationConfig
from iii_helpers.observability import OtelConfig
from iii_helpers.stream import (
    StreamDeleteInput,
    StreamGetInput,
    StreamListGroupsInput,
    StreamListInput,
    StreamSetInput,
)
from websockets.asyncio.client import ClientConnection

from . import _wire_json
from . import streams as _streams
from ._channels import resolve_headers
from ._fn import attach
from ._fx_env import FX_ENV, WorkerFx, parse_fx_env, parse_fx_option
from ._interface import Interface
from .errors import (
    InvocationError,
    ObserveRejection,
    RegistrationRejectedError,
    StreamAbortedError,
    _wrap_wire_error,
)
from .filter._value import ABSENT, to_json_value
from .format_utils import extract_request_format, extract_response_format
from .function_ref import FunctionRef
from .iii_constants import (
    DEFAULT_ENGINE_URL,
    DEFAULT_RECONNECTION_CONFIG,
    MAX_QUEUE_SIZE,
    ConnectionStateCallback,
    IIIConnectionState,
    InitOptions,
)
from .iii_types import (
    FEATURE_FX_CONTEXT_V1,
    FEATURE_FX_FUNCTION_POLICY_V1,
    FEATURE_FX_PUBLICATION_V1,
    FEATURE_OBSERVE_CAPTURE,
    FEATURE_OBSERVE_V1,
    FEATURE_OBSERVE_V2,
    LEGACY_ON_DEPRECATION,
    SDK_FEATURES,
    ActivationWire,
    CallActionEnqueue,
    CallActionVoid,
    CallerWire,
    CallRequest,
    FunctionRegisteredMessage,
    InvocationResultMessage,
    InvokeFunctionMessage,
    MessageType,
    ObserveMessage,
    ObserverAddedMessage,
    ObserveResultMessage,
    ObserverInfoWire,
    ObserverRemovedMessage,
    ObserverStateChangedMessage,
    RegisterFunctionFormat,
    RegisterFunctionInput,
    RegisterFunctionMessage,
    RegistrationRejectedMessage,
    StreamChannelRef,
    UnobserveMessage,
    UnregisterFunctionMessage,
    WorkerRegisteredMessage,
    legacy_on,
)
from .invocation_context import (
    ActiveInvocation,
    InvocationContext,
    current_context,
    guard_exit,
    original_error,
    public_context,
    remove_client,
    reset_context,
    run_in_thread,
    set_context,
)
from .observable import (
    OBSERVE_HOOK_TIMEOUT_S,
    ActiveSet,
    CallLike,
    Delivery,
    FunctionObservers,
    HookQueue,
    Level,
    Observer,
    is_async_callable,
    same_data,
)
from .observe_types import (
    AddedHook,
    Call,
    DeliverHook,
    Key,
    MatchHook,
    MatchKeys,
    MatchPredicate,
    ObserveReason,
    ObserverOptions,
    ObserveSource,
    RemovedHook,
    Target,
)
from .observe_wire import (
    build_observe_message,
    build_observer_ack,
    caller_for,
    decode_activation,
    decode_caller,
    decode_error,
    decode_observe_depth,
    snapshot,
    strip_caller,
)
from .observer_handle import ObserverHandle, to_observer_state
from .payload_function_ref import has_function_ref
from .process_marker import announce_process
from .reporter import FunctionStatus, Reporter
from .stream import IStream
from .streams import InputStream, OutputStream, Pipe
from .types import RemoteFunctionData

RemoteFunctionHandler = Callable[[Any], Awaitable[Any]]

_HTTP_INVOCATION_DEPRECATION = (
    "HttpInvocationConfig is deprecated (iii-http-functions) and will be removed in an upcoming release. "
    "Behavior is unchanged for now. Migration guide: https://iii.dev/docs/upgrading/migrate-from-http-functions"
)
TResult = TypeVar("TResult")
AddedT = TypeVar("AddedT", bound=AddedHook)
RemovedT = TypeVar("RemovedT", bound=RemovedHook)
MatchT = TypeVar("MatchT", bound=MatchPredicate)
DeliverT = TypeVar("DeliverT", bound=DeliverHook)

log = logging.getLogger("iii.iii")

# JSON envelopes up to this size are sent as one text frame.
_MAX_JSON_FRAME_BYTES = 16 * 1024 * 1024
# Outbound and inbound JSON message limit (67,108,864 bytes).
_MAX_JSON_OUTBOUND_BYTES = 64 * 1024 * 1024
_MAX_JSON_MESSAGE_BYTES = 64 * 1024 * 1024
# A publication_id of the length of every one: a registration must fit with it.
_PUBLICATION_ID_SIZE_PROBE = "00000000-0000-0000-0000-000000000000"
# Seconds after the socket opens before a missing engine hello is logged. The
# same in every SDK.
_HELLO_WARN_AFTER_S = 10.0
# Python websockets takes strings per fragment, so boundaries are UTF-8 safe.
_JSON_FRAGMENT_BYTES = 1024 * 1024


def _json_fragments(payload: bytes) -> Iterator[str]:
    """Yield UTF-8 text fragments no larger than the frame payload limit."""
    offset = 0
    while offset < len(payload):
        end = min(offset + _JSON_FRAGMENT_BYTES, len(payload))
        while end < len(payload) and payload[end] & 0b11000000 == 0b10000000:
            end -= 1
        yield payload[offset:end].decode("utf-8")
        offset = end


#: Frames of the observe family: held while a new connection has not said
#: whether its engine supports observe, and dropped when it does not.
_OBSERVE_FAMILY = frozenset(
    {
        MessageType.OBSERVE.value,
        MessageType.UNOBSERVE.value,
        MessageType.OBSERVER_ACK.value,
        MessageType.INVOCATIONS_OBSERVED.value,
        MessageType.LOCAL_INVOCATION_STATS.value,
    }
)


def _observer_id_conflict(observer_id: str) -> ObserveRejection:
    """What ``observe`` raises for an id a handle of this client holds (decision 56)."""
    return ObserveRejection("OBSERVER_ID_CONFLICT", f"observe: observer id already in use: {observer_id}")


_UNSUPPORTED_REASON: ObserveReason = {
    "code": "UNSUPPORTED",
    "message": "the engine does not support observe (no observe.v1 in its features); upgrade it to 0.25 or later",
}

#: Source fields that are not part of the 0.26 SDK API: ``observe`` refuses them
#: (``INVALID_ARGS``) instead of dropping them. A 0.26 engine still translates them
#: from 0.25 and release candidate SDKs; this SDK never sends them.
_REMOVED_SOURCE_FIELDS = ("on", "deliver")
#: Rejections of one function's registration: the connection stays open.
_FUNCTION_REJECTIONS = frozenset({
    "FUNCTION_NAMESPACE_CONFLICT", "INVALID_ARGS_FORMAT", "INVALID_FUNCTION_POLICY", "UNSUPPORTED",
})

#: The second argument of a hook method that was not passed (``on_observer_added("id")``).
_MISSING: Any = object()


def _clone_value(value: Any) -> Any:
    """Local dispatch hands the handler a copy of the caller's payload and the
    caller a copy of the result (value semantics, as over the wire, README
    §11.8): a deep copy, or the JSON form for what cannot be copied."""
    if value is None or isinstance(value, (str, int, float, bool)):
        return value
    try:
        return copy.deepcopy(value)
    except Exception:
        # What the remote path would carry: members JSON cannot encode are left out.
        mapped = to_json_value(value)
        return None if mapped is ABSENT else mapped


def _in_activation() -> bool:
    """The running invocation is an observer activation: the engine's frame carried ``activation``."""
    ctx = current_context()
    return ctx is not None and ctx.activation is not None


def _handler_error_body(error: BaseException) -> dict[str, Any]:
    """The error a handler's failure becomes, the same on the local and the remote path:
    an :class:`InvocationError` (raised by the handler, or a call it made that
    failed, re-raised) keeps its code, message, stacktrace and details; anything
    else is ``invocation_failed``. The Go and Rust SDKs do the same. A code or
    message that is not a string is not kept, nor details that are not a dict:
    the engine could not decode the answer."""
    if isinstance(error, InvocationError) and isinstance(error.code, str) and isinstance(error.message, str):
        body: dict[str, Any] = {"code": error.code, "message": error.message}
        if isinstance(error.stacktrace, str):
            body["stacktrace"] = error.stacktrace
        if isinstance(error.details, dict):
            body["details"] = error.details
        return body
    return {
        "code": "invocation_failed",
        "message": str(error),
        "stacktrace": "".join(traceback.format_exception(type(error), error, error.__traceback__)),
    }


def _answer_error_body(error: BaseException) -> dict[str, Any]:
    """The error a call answers with when its ``on_observation_deliver`` raised:
    an :class:`ObserveRejection` keeps its code and message, anything else is a
    handler failure (:func:`_handler_error_body`)."""
    if isinstance(error, ObserveRejection):
        return {"code": error.code, "message": error.message}
    return _handler_error_body(error)


def _routed_matched(delivery: Delivery | None, active: ActiveSet, hook: DeliverHook | None) -> list[str] | None:
    """A routed answer's ``matched``: the ids the function's match hook
    matched, ``[]`` when it matched none or could not run, and ``None`` for a
    function without one or with a deliver hook (its answer says
    ``delivered``)."""
    if hook is not None or active.match is None:
        return None
    if delivery is None or delivery.matched is None:
        return []
    return delivery.matched


@dataclass
class _SpanOutcome:
    result: Any = None
    traceparent: str | None = None


def _trace_payloads_enabled() -> bool:
    """Whether the process records calls' payloads at all
    (``III_DISABLE_TRACE_PAYLOADS`` is neither ``1`` nor ``true``)."""
    return os.environ.get("III_DISABLE_TRACE_PAYLOADS", "").lower() not in ("1", "true")


def _never_record(data: Any) -> bool:
    """The rule of ``trace_payloads=False``: no call's payloads."""
    return False


def _trace_payloads_rule(trace_payloads: Any) -> Callable[[Any], bool] | None:
    """The rule of a function's ``trace_payloads`` option (``None``: every
    call's payloads). ``TypeError`` when it is neither a bool nor a
    synchronous callable."""
    if isinstance(trace_payloads, bool):
        return None if trace_payloads else _never_record
    if not callable(trace_payloads):
        raise TypeError(f"trace_payloads must be bool or callable, got {type(trace_payloads).__name__}")
    if is_async_callable(trace_payloads):
        raise TypeError("trace_payloads must be a synchronous callable, got an async one")
    return cast(Callable[[Any], bool], trace_payloads)


def _check_trace_error_details(trace_error_details: Any) -> None:
    """``TypeError`` when a function's ``trace_error_details`` option is not a bool."""
    if not isinstance(trace_error_details, bool):
        raise TypeError(f"trace_error_details must be bool, got {type(trace_error_details).__name__}")


def _records_payloads(
    span_recording: bool,
    process_enabled: bool,
    rule: Callable[[Any], bool] | None,
    data: Any,
) -> bool:
    """Whether a call's payloads are recorded: only on a recording span, only
    while the process records payloads at all, and then as the function's
    ``rule`` says for its input (``True`` without one). The rule runs only
    when the first two hold, and only ``True`` admits: a rule that raises
    (``SystemExit`` and ``KeyboardInterrupt`` included, as a handler's are
    contained), or returns anything else (an awaitable included), counts as
    ``False``."""
    if not (span_recording and process_enabled):
        return False
    if rule is None:
        return True
    try:
        admitted = rule(data)
        if inspect.iscoroutine(admitted):
            # An async predicate's answer is not known here: record nothing,
            # and close the coroutine so it is not reported as never awaited.
            admitted.close()
    except BaseException as error:
        # Only the type: the error's message and traceback can quote the input.
        log.debug(
            "A trace_payloads predicate raised %s: the call's payloads are not recorded",
            type(error).__name__,
        )
        return False
    return admitted is True


def _error_type(error: BaseException) -> str:
    """The ``exception.type`` a function with ``trace_error_details=False``
    records for ``error``: its code when it carries one, else its class as
    ``Span.record_exception`` names it. Only the SDK's own errors have a code
    here: the ``code`` of another (``SystemExit``) can hold any text."""
    if isinstance(error, (InvocationError, ObserveRejection, RegistrationRejectedError)):
        if isinstance(error.code, str) and error.code:
            return error.code
    cls = type(error)
    return cls.__qualname__ if cls.__module__ == "builtins" else f"{cls.__module__}.{cls.__qualname__}"


def _log_failure(details: bool, error: BaseException, message: str, *args: Any) -> None:
    """Logs a failed call with its error's traceback, or with only the error's
    type when its function has ``trace_error_details=False``."""
    if details:
        log.error(message, *args, exc_info=error, stacklevel=2)
    else:
        log.error(f"{message}: %s", *args, _error_type(error), stacklevel=2)


#: sdk.md §3: a local call nested deeper than this goes through the engine.
_MAX_LOCAL_DEPTH = 64

#: Why ``call`` refuses a call through an observer that names metadata (v2
#: §4.6, decision 53); the same message in every SDK.
_OBSERVER_CALL_METADATA = "a call through an observer takes no metadata; its target receives the observer's metadata"

#: Why ``call`` refuses an enqueued payload that holds streams (R9).
_STREAM_NOT_ALLOWED = (
    "streams need a live call and cannot be queued: the job can run after the stream expired, and a retry "
    "cannot read it again. Call without an action, or with CallAction.Void()"
)


@dataclass(repr=False)
class _FxScope:
    client: "III"
    socket: ClientConnection | None
    reference: str
    active: bool = True


_fx_scope: contextvars.ContextVar[_FxScope | None] = contextvars.ContextVar("iii_fx_scope", default=None)


@dataclass
class _Request:
    """One ``call`` request, normalized, with the path it takes."""

    function_id: str
    payload: Any
    action: Any
    metadata: Any
    namespace: str | None
    timeout_ms: int
    #: A call through this observer: it runs the observer's target.
    observer_id: str | None = None
    #: The exact policy-bearing registration selected before crossing to the SDK loop.
    policy: RemoteFunctionData | None = None
    #: The local function when the call runs in-process.
    local: RemoteFunctionData | None = None
    state: FunctionObservers | None = None
    #: The payload holds stream values (``InputStream``, ``OutputStream``, raw sources).
    streams: bool = False


@dataclass
class _LocalInvocation:
    """What a local call works on: its context, the input and metadata its
    handler sees, those its delivery sees (``call_input``,
    ``call_metadata``), and the active set and deliver hook it started
    with."""

    ctx: ActiveInvocation
    state: FunctionObservers
    active: ActiveSet
    hook: DeliverHook | None
    input: Any = None
    metadata: Any = None
    call_input: Any = None
    call_metadata: Any = None
    #: The streams its handler receives (the guard settles them when it returns).
    tracked: list[Any] = field(default_factory=list)
    #: The sinks built in this process in the caller's payload: the call waits for them (R4).
    sinks: list[Any] = field(default_factory=list)
    #: The InputStreams the caller passed, handed off to the handler: aborted when the call fails.
    sources: list[Any] = field(default_factory=list)
    started_at_ms: float = field(default_factory=lambda: time.time() * 1000.0)
    t0: float = field(default_factory=time.perf_counter)

    @property
    def delivers(self) -> bool:
        """It has a deliver hook or observers: the call is delivered when it ends."""
        return self.hook is not None or bool(self.active.observers)


def _metadata_passing_mode(handler: Callable[..., Any]) -> str:
    """Decide how (if at all) to forward per-invocation metadata to a handler.

    Only handlers that explicitly declare a parameter named ``metadata``
    receive the sidecar; every other signature keeps its exact pre-metadata
    call shape (``handler(data)``), so existing handlers, including ones
    with unrelated optional parameters, ``*args``, or ``**kwargs``, keep
    working unchanged. Returns one of:

    - ``"positional"``: ``metadata`` is the second positional parameter
      (e.g. ``def handler(data, metadata=None)``).
    - ``"keyword"``: ``metadata`` is keyword-only
      (e.g. ``def handler(data, *, metadata=None)``).
    - ``"none"``: no ``metadata`` parameter; omit metadata.

    If the signature cannot be introspected (some builtins/C callables),
    falls back to ``"none"`` to preserve back-compat.
    """
    try:
        sig = inspect.signature(handler)
    except (ValueError, TypeError):
        return "none"

    meta_param = sig.parameters.get("metadata")
    if meta_param is None:
        return "none"
    if meta_param.kind == inspect.Parameter.KEYWORD_ONLY:
        return "keyword"

    positional = [
        p
        for p in sig.parameters.values()
        if p.kind in (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)
    ]
    if len(positional) >= 2 and positional[1].name == "metadata":
        return "positional"
    return "none"


def _resolve_format(fmt: Any) -> Any | None:
    """Resolve a format value: if it's a type (e.g. Pydantic model), convert to JSON Schema."""
    if fmt is None:
        return None
    if isinstance(fmt, type):
        from .format_utils import python_type_to_format

        return python_type_to_format(fmt)
    return fmt


def _detect_project_name(cwd: str | None = None) -> str | None:
    """Return a project identifier for telemetry, derived from the current working directory.

    Reads ``[project] name`` from ``pyproject.toml`` if present at ``cwd``;
    otherwise falls back to the basename of ``cwd``. Returns ``None`` only
    when both signals are unavailable (e.g. cwd is the filesystem root, or
    the Python runtime has no TOML parser and no readable cwd basename).

    No directory walking, only inspects ``cwd`` itself, so the SDK never
    reads files outside the user's explicit working directory.
    """
    try:
        cwd = cwd or os.getcwd()
        manifest = os.path.join(cwd, "pyproject.toml")
        if os.path.isfile(manifest):
            import importlib

            try:
                tomllib = importlib.import_module("tomllib")  # Python 3.11+
            except ImportError:
                tomllib = None
            if tomllib is not None:
                with open(manifest, "rb") as fh:
                    data = tomllib.load(fh)
                name = data.get("project", {}).get("name")
                if isinstance(name, str) and name.strip():
                    return name.strip()
    except Exception:
        pass

    if not cwd:
        return None
    base = os.path.basename(cwd).strip()
    return base or None


@contextmanager
def _failure_types(
    span: Any, trace_error_details: bool, traceparent: Callable[[], str | None]
) -> Iterator[None]:
    """With ``trace_error_details=False`` the span records nothing of what
    leaves it by itself. An error that leaves it unrecorded (the SDK's own,
    recording a result for example) marks ``span`` failed by its type alone
    and leaves as a :class:`_TraceContextError`, as a handler's does: the call
    is then answered and logged without the error's text."""
    try:
        yield
    except _TraceContextError:
        raise  # the handler's error, which `_execute_span` recorded
    except Exception as error:
        if trace_error_details:
            raise
        from opentelemetry import trace

        span.add_event("exception", {"exception.type": _error_type(error)})
        span.set_status(trace.StatusCode.ERROR)
        raise _TraceContextError(traceparent()) from error


class _TraceContextError(Exception):
    """Wraps a handler exception with the response traceparent from the active span."""

    def __init__(self, traceparent: str | None) -> None:
        self.traceparent = traceparent


class _QueuedFrame(dict[str, Any]):
    """A frame in the queue, with its place among what the worker made (``III._order``)."""

    _order = 0


@dataclass(frozen=True)
class _PendingInvocation:
    """Pending invocation record kept on the SDK until the engine responds.

    ``function_id`` is preserved so the timeout and error-wrapping paths
    can name the target without plumbing it through every call site.
    """

    future: asyncio.Future[Any]
    function_id: str


class _ObserveHost:
    """What the host side (:class:`FunctionObservers`) and the reporter need
    from the client. Frames are only sent from the SDK loop."""

    reporter: Reporter

    def __init__(self, client: "III") -> None:
        self._client = client

    # ── ReporterHost ───────────────────────────────────────────────────────

    def online(self) -> bool:
        return self._client._observe_online()

    def status(self, function_id: str) -> FunctionStatus:
        client = self._client
        fn = client._functions.get(function_id)
        state = fn.observe if fn is not None else None
        if not isinstance(state, FunctionObservers) or state.released_epoch == client._connection_epoch:
            return "gone"
        return "ready" if state.confirmed_epoch == client._connection_epoch else "wait"

    def send_frame(self, data: str, on_failure: Callable[[BaseException], None] | None = None) -> bool:
        return self._client._send_frame(data, on_failure) is not None

    def unsent_bytes(self) -> int:
        return self._client._unsent_bytes()

    def call_soon(self, callback: Callable[[], None]) -> None:
        try:
            self._client._loop.call_soon_threadsafe(callback)
        except RuntimeError:
            pass  # the loop is closed (shutdown)

    def call_later(self, delay_s: float, callback: Callable[[], None]) -> None:
        try:
            self._client._loop.call_soon_threadsafe(self._client._loop.call_later, delay_s, callback)
        except RuntimeError:
            pass

    # ── ObserveHost ────────────────────────────────────────────────────────

    def identity(self) -> dict[str, str]:
        client = self._client
        identity = {"worker_name": client._worker_name()}
        if client._worker_id is not None:
            identity = {"worker_id": client._worker_id, **identity}
        return identity

    def send_ack(
        self,
        function_id: str,
        namespace: str | None,
        observer_id: str,
        revision: int,
        error: dict[str, str] | None,
        on_sent: Callable[[], None] | None = None,
    ) -> None:
        # Sent in order with the report frames (FIFO on the SDK loop); never
        # queued while disconnected: the next functionregistered re-acks.
        client = self._client
        data = client._prepare_json(build_observer_ack(function_id, namespace, observer_id, revision, error))

        def send() -> None:
            client._send_frame(data, on_sent=on_sent)

        if threading.current_thread() is client._thread:
            send()
        else:
            self.call_soon(send)

    def added_hook(self, function_id: str, level: Level) -> AddedHook | None:
        client = self._client
        return client._worker_added if level == "worker" else client._added_hooks.get(function_id)

    def removed_hook(self, function_id: str, level: Level) -> RemovedHook | None:
        client = self._client
        return client._worker_removed if level == "worker" else client._removed_hooks.get(function_id)

    def match_hook(self, function_id: str) -> MatchHook | None:
        return self._client._match_hooks.get(function_id)

    def hook_queue(self, function_id: str) -> HookQueue:
        queues = self._client._hook_queues
        queue = queues.get(function_id)
        if queue is None:
            queue = queues[function_id] = HookQueue(function_id)
        return queue

    async def invoke_hook(self, hook: AddedHook | RemovedHook, obs: Observer) -> None:
        if is_async_callable(hook):
            await cast(Awaitable[None], hook(obs))
            return
        # A sync hook runs on a thread of its own, so it may call the sync SDK API.
        result = await run_in_thread(hook, obs)
        if inspect.isawaitable(result):
            await result

    def hook_timeout_s(self) -> float:
        return self._client._observe_hook_timeout_s

    def trace_headers(self) -> tuple[str | None, str | None]:
        return self._client._inject_traceparent(), self._client._inject_baggage()

    def on_sdk_thread(self) -> bool:
        return threading.current_thread() is self._client._thread

    def delivers_v2(self) -> bool:
        return self._client._delivers_v2()


# The upgrade guide the removed 0.25 trigger APIs point to.
_UPGRADE_GUIDE = "https://iii.dev/docs/upgrading/from-0-25-x"
_TRIGGER_TYPE_SECTION = "#move-a-trigger-type-to-an-observable-function"


class III:
    """WebSocket client for communication with the III Engine.

    Use ``register_worker(address, options)`` as the primary entry point.
    It creates the client and blocks until the connection is established.

    Args:
        address: WebSocket URL of the III engine (e.g. ``ws://localhost:49134``).
            The constructor requires this value. ``register_worker`` can resolve it from
            ``III_URL`` or ``DEFAULT_ENGINE_URL``.
        options: Optional configuration. See ``InitOptions``.

    Examples:
        >>> from iii import register_worker, InitOptions
        >>> worker = register_worker('ws://localhost:49134', InitOptions(worker_name='my-worker'))
    """

    # Resolved once at construction. ``None`` means omit ``fx`` from registration.
    _fx: WorkerFx | None = None

    def _call_namespace(self, explicit: str | None, source: str) -> str | None:
        """The namespace one call or one binding resolves in.

        ``None`` inherits the worker's. A blank one raises: named and left empty
        asks for the opposite of what absent asks for, and the two are only ever
        confused by accident. Python's ``or`` treats ``""`` as falsy, so a blank
        namespace was silently replaced by the worker's here while Node and Rust
        forwarded it and Go dropped it -- one mistake, four behaviours.

        Raises:
            ValueError: when ``explicit`` is present and holds only whitespace.
        """
        if explicit is not None and not explicit.strip():
            raise ValueError(
                f"namespace is empty: {source} was set to {explicit!r}. Give it a name, or "
                "leave it unset to stay in this worker's namespace."
            )
        return explicit if explicit is not None else self._worker_namespace()

    def _invocation_namespace(
        self, explicit: str | None, function_id: str, source: str = "CallRequest.namespace"
    ) -> str | None:
        """Resolve one invocation namespace.

        An explicit namespace wins. Otherwise, engine-owned builtins
        (``engine::*`` and ``configuration::*``) resolve in ``default`` and all
        other calls inherit this worker's namespace.
        """
        namespace = self._call_namespace(explicit, source)
        if explicit is None and function_id.startswith(("engine::", "configuration::")):
            return "default"
        return namespace

    def _destination_worker_namespace(self) -> str:
        """The announced namespace of this socket, or the one used on connect."""
        if self._ws is not None:
            return self._socket_namespace
        return self._worker_namespace() or "default"

    def _worker_namespace(self) -> str | None:
        """Effective worker namespace: explicit option, then ``III_NAMESPACE`` env,
        else ``None`` (the engine applies its ``default`` namespace).

        A declared-but-blank namespace raises rather than reading as "no
        namespace". The two mean opposite things: absent asks for the engine's
        default, blank names a namespace and gives nothing to name it with.
        Read as absent, the worker registers in ``default``, and every call and
        observer it makes now follows it there -- a whole project quietly
        serving from the wrong namespace, and the one thing an operator cannot
        see by reading the declaration.

        Raises:
            ValueError: when either source is present and holds only whitespace.
        """
        declared = self._options.namespace
        if declared is not None:
            if not declared.strip():
                raise ValueError(
                    f"namespace is empty: InitOptions.namespace was set to {declared!r}. "
                    "Give it a name, or leave it unset to register in `default`."
                )
            return declared

        # III_NAMESPACE is left alone when blank. ``FOO=`` is how a shell says
        # "not set" -- ``III_NAMESPACE=${NS}`` with NS unset produces exactly
        # that -- so reading it as absent is what the caller meant, and absent
        # is a namespace a worker may legitimately have none of. Only the
        # option is a mistake: nobody writes a namespace parameter and passes
        # nothing on purpose.
        managed = os.environ.get("III_NAMESPACE")
        return managed if managed and managed.strip() else None

    def __init__(self, address: str, options: InitOptions | None = None) -> None:
        self._address = address
        self._options = options or InitOptions()
        # Validate both sources before starting the worker, even the overridden option.
        self._fx = parse_fx_env(os.environ.get(FX_ENV))
        option_tiers = parse_fx_option(self._options.fx)
        if option_tiers is not None:
            if self._fx is None:
                self._fx = {"tiers": option_tiers}
            elif "tiers" in self._fx:
                log.warning('%s "tiers" override InitOptions.fx tiers', FX_ENV)
            else:
                self._fx["tiers"] = option_tiers
        self._ws: ClientConnection | None = None
        self._socket_namespace = "default"
        self._functions: dict[str, RemoteFunctionData] = {}
        self._pending: dict[str, _PendingInvocation] = {}
        self._queue: list[_QueuedFrame] = []
        self._reconnect_task: asyncio.Task[None] | None = None
        self._running = False
        self._receiver_task: asyncio.Task[None] | None = None
        self._reconnection_config = (
            self._options.reconnection_config or DEFAULT_RECONNECTION_CONFIG
        )
        self._reconnect_attempt = 0
        self._connection_state: IIIConnectionState = "disconnected"
        # Must exist before the auto-connect below: the loop thread calls
        # _set_connection_state as soon as connect_async starts.
        self._connection_listeners: list[ConnectionStateCallback] = []
        self._worker_id: str | None = None
        # Set when the engine fatally rejects this worker's registration
        # (e.g. a namespace/name collision). Terminal: no reconnect follows.
        self._fatal_error: RegistrationRejectedError | None = None
        self._reattach_token: str | None = None

        # observe (0.25). Observers this worker created, by the id each holds,
        # replayed (same id) on every connection, until disposed. Changed under
        # `_observers_lock` (any thread), together with scheduling the frame
        # the change sends, so the frames of one id leave in the order of the
        # changes.
        self._observers: dict[str, ObserverHandle] = {}
        self._observers_lock = threading.Lock()
        # SDK loop: per id, the handles whose `observe` went out on the current
        # connection, oldest first; the engine's answers are attributed by
        # their order (decision 56).
        self._observe_sent: dict[str, list[ObserverHandle]] = {}
        # The engine's features (`WorkerRegistered.features`), kept across a
        # disconnect until the next `WorkerRegistered` replaces them.
        self._engine_features: frozenset[str] = frozenset()
        self._legacy_on_warned = False
        # `WorkerRegistered` arrived on the current connection.
        self._registered_on_connection = False
        # It did not within `_HELLO_WARN_AFTER_S`: frames stop waiting for it.
        self._hello_overdue = False
        # The writes of this connection's registrations and of what waited for
        # them: a later frame goes out after them.
        self._start_sends: list[asyncio.Future[Any]] = []
        # Orders the observers and the queued frames as the worker made them.
        self._order = itertools.count(1)
        self._policy_changed = asyncio.Event()
        # SDK-loop indexes, bounded by live entries (never a queue of retired attempts).
        self._publications: dict[str, RemoteFunctionData] = {}
        self._effective_functions: dict[str, RemoteFunctionData] = {}
        # Bumped on every connection: `functionregistered` confirms a function on one.
        self._connection_epoch = 0
        self._hooks_inactive_warned: set[str] = set()
        self._observe_hook_timeout_s = OBSERVE_HOOK_TIMEOUT_S
        # Observer hooks: the worker's, and each function's by id. Kept across
        # unregister() and a later registration of the same id.
        self._worker_added: AddedHook | None = None
        self._worker_removed: RemovedHook | None = None
        self._added_hooks: dict[str, AddedHook] = {}
        self._removed_hooks: dict[str, RemovedHook] = {}
        self._match_hooks: dict[str, MatchHook] = {}
        self._deliver_hooks: dict[str, DeliverHook] = {}
        # The hooks of each function id run one at a time, across
        # unregister() and a later registration of the id (SDK loop).
        self._hook_queues: dict[str, HookQueue] = {}
        # Logged once each: a hook id no function of this worker has, and a
        # function an engine without observe.v2 cannot host.
        self._hook_ids_warned: set[str] = set()
        # The check for those ids runs this long after the connection is
        # registered, or after a hook is set by id, so the registrations of
        # the worker's setup code are in place by then.
        self._hook_id_check_delay_s = 1.0
        self._hook_id_check: asyncio.TimerHandle | None = None
        self._unsupported_warned: set[str] = set()
        # Tasks nobody awaits (local `void` calls, report frames): kept alive here.
        self._background: set[asyncio.Future[Any]] = set()
        # Bytes of frames handed to the socket and not written yet, and their writes.
        self._inflight_bytes = 0
        self._frame_sends: set[asyncio.Future[Any]] = set()
        # The writes of calls held for a WorkerRegistered, by invocation id: the
        # caller that stops waiting cancels its write if still pending.
        self._held_sends: dict[str, asyncio.Future[None]] = {}
        # User callbacks that must not run on the event loop (observer state
        # listeners): one thread, so they run in order.
        self._callbacks = ThreadPoolExecutor(max_workers=1, thread_name_prefix="iii-callbacks")
        self._observe_host = _ObserveHost(self)
        self._reporter = Reporter(self._observe_host)
        self._observe_host.reporter = self._reporter
        # iii fx: the `interface.json` of the worker, read once at the start.
        self._interface, interface_warning = Interface.from_env()
        if interface_warning:
            log.warning(interface_warning)

        # Background event loop thread
        self._loop = asyncio.new_event_loop()
        # Host name lookups (stream sockets to `localhost`) keep working after the main thread returned.
        self._loop.set_default_executor(_streams._SdkExecutor())
        # Streams received by this worker open their sockets on this loop.
        self._stream_binding = _streams._Binding(address, self._options.headers, self._loop)
        self._thread = threading.Thread(target=self._loop.run_forever, daemon=False)
        self._loop.call_soon(self._reporter.start)

        # Lets `iii ps` find this worker however it was started.
        self._remove_process_marker = announce_process(
            address,
            os.environ.get("III_WORKER_NAME") or self._options.worker_name or f"{platform.node()}:{os.getpid()}",
        )

        # Auto-connect (non-blocking, matches Node.js constructor behavior)
        self._connected_event = threading.Event()
        # Own the initial attempt before the loop starts: it can hold a socket
        # that shutdown cannot yet find in _ws.
        self._initial_connect_task = self._loop.create_task(self.connect_async())
        self._initial_connect_task.add_done_callback(self._background_done)
        self._thread.start()
        # For `current_client()`, and the definitions of `fn`.
        attach(self)

    def _run_on_loop(self, coro: Coroutine[Any, Any, TResult]) -> TResult:
        if threading.current_thread() is self._thread:
            raise RuntimeError(
                "Cannot call sync SDK methods from the event loop thread. Use async handler methods instead."
            )
        future = asyncio.run_coroutine_threadsafe(coro, self._loop)
        return future.result()

    def _schedule_on_loop(self, coro: Coroutine[Any, Any, object]) -> None:
        asyncio.run_coroutine_threadsafe(coro, self._loop)

    # Connection management

    def _wait_until_connected(self) -> None:
        """Block until the WebSocket connection to the engine is established."""
        # A terminal registration rejection (e.g. a worker-name collision) is not
        # retryable: surface the typed error so callers observe the export
        # contract instead of a generic ConnectionError or a hung call.
        if self._fatal_error is not None:
            raise self._fatal_error
        if self._connection_state == "connected":
            return
        if self._connection_state == "failed":
            raise ConnectionError(f"Connection to {self._address} failed")
        connected = self._connected_event.wait(timeout=30)
        if self._fatal_error is not None:
            raise self._fatal_error
        if cast(IIIConnectionState, self._connection_state) == "failed":
            raise ConnectionError(
                f"Connection to {self._address} failed after max retries"
            )
        if not connected:
            log.warning(
                f"Timed out after 30s waiting for connection to {self._address}; "
                "continuing to retry in background"
            )

    def shutdown(self) -> None:
        """Gracefully shut down the client, releasing all resources.

        Cancels any pending reconnection attempts, rejects all in-flight
        invocations with an error, closes the WebSocket connection, and
        stops the background event-loop thread.  After this call the
        instance must not be reused. The client leaves the clients of the
        process: out of a handler, ``current_client()`` no longer gives it. A
        handler of it that still runs (or work that has its context) keeps it.

        Examples:
            >>> worker = register_worker('ws://localhost:49134')
            >>> # ... do work ...
            >>> worker.shutdown()
        """
        self._run_on_loop(self.shutdown_async())
        self._loop.call_soon_threadsafe(self._loop.stop)
        self._thread.join(timeout=5)
        self._callbacks.shutdown(wait=False)

    async def connect_async(self) -> None:
        """Connect to the III Engine via WebSocket.

        Initializes OpenTelemetry (if configured), attaches the event loop,
        and establishes the WebSocket connection. This is called automatically
        during construction; use it only if you need to reconnect manually
        from an async context.
        """
        self._running = True
        from iii_helpers.observability.telemetry import attach_event_loop, init_otel

        loop = asyncio.get_running_loop()
        otel_cfg = OtelConfig()
        if self._options.otel:
            if isinstance(self._options.otel, OtelConfig):
                otel_cfg = self._options.otel
            else:
                otel_cfg = OtelConfig(**self._options.otel)
        # Telemetry dials the same engine with the same headers, unless the caller set its own.
        # Headers use `is None`: an explicit `{}` selects no headers and must not inherit the
        # main connection's (which carry III_TOKEN). A blank URL is not a selection, so it keeps `or`.
        otel_cfg = replace(
            otel_cfg,
            engine_ws_url=otel_cfg.engine_ws_url or self._address,
            engine_ws_headers=(
                resolve_headers(self._options.headers)
                if otel_cfg.engine_ws_headers is None
                else otel_cfg.engine_ws_headers
            ),
        )
        init_otel(config=otel_cfg, loop=loop)
        attach_event_loop(loop)
        self._set_connection_state("connecting")
        await self._do_connect()

    async def shutdown_async(self) -> None:
        """Gracefully shut down the client, releasing all resources.

        Cancels any pending reconnection attempts, rejects all in-flight
        invocations with an error, closes the WebSocket connection, and
        stops the background event-loop thread.  After this call the
        instance must not be reused. The client leaves the clients of the
        process: out of a handler, ``current_client()`` no longer gives it. A
        handler of it that still runs (or work that has its context) keeps it.

        Examples:
            >>> worker = register_worker('ws://localhost:49134')
            >>> # ... do work ...
            >>> await worker.shutdown_async()
        """
        await self._on_sdk_loop(self._shutdown_on_loop())

    async def _shutdown_on_loop(self) -> None:
        remove_client(self)
        # What waits for the hello of an open connection has no other to go out on.
        self._flush_queue()
        self._running = False
        self._publications.clear()
        self._effective_functions.clear()
        self._policy_changed.set()
        self._remove_process_marker()

        for task in (self._initial_connect_task, self._reconnect_task, self._receiver_task):
            if task and not task.done():
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass

        # Last chance for buffered reports and counters to reach the engine.
        try:
            self._reporter.flush()
            self._reporter.send_stats()
        except Exception:
            log.exception("Failed to flush observed invocations on shutdown")
        self._reporter.stop()
        sends = [t for t in self._frame_sends if not t.done()]
        if sends:
            await asyncio.wait(sends, timeout=2)

        # Reject all pending invocations
        for invocation_id, pending in list(self._pending.items()):
            if not pending.future.done():
                pending.future.set_exception(
                    InvocationError(
                        code="SHUTDOWN",
                        message="iii is shutting down",
                        function_id=pending.function_id,
                        invocation_id=invocation_id,
                    )
                )
        self._pending.clear()

        if self._ws:
            await self._ws.close()
            self._ws = None

        self._set_connection_state("disconnected")

        from iii_helpers.observability.telemetry import shutdown_otel_async

        await shutdown_otel_async()

        # Schedule the event loop to stop on the next iteration so the
        # non-daemon background thread exits and the process can terminate.
        self._loop.call_soon(self._loop.stop)

    async def _do_connect(self) -> None:
        ws: ClientConnection | None = None
        try:
            log.debug(f"Connecting to {self._address}")
            metadata = self._get_worker_metadata()
            reserved = "x-iii-worker-namespace"
            headers = {
                key: value
                for key, value in (resolve_headers(self._options.headers) or {}).items()
                if key.lower() != reserved
            }
            if (namespace := metadata["namespace"]) is not None:
                headers[reserved] = base64.urlsafe_b64encode(namespace.encode("utf-8")).decode("ascii").rstrip("=")
            ws = await websockets.connect(
                self._address,
                additional_headers=headers or None,
                max_size=_MAX_JSON_MESSAGE_BYTES,
            )
            log.info(f"Connected to {self._address}")
            try:
                await self._on_connected(ws, metadata)
            except (websockets.ConnectionClosed, OSError):
                # Setup writes precede the receiver. A closed transport may
                # still have the engine's final rejection buffered for recv().
                if self._ws is ws:
                    self._ws = None
                await self._recover_setup_rejection(ws)
                raise
        except asyncio.CancelledError:
            # Shutdown closes the published connection. Before publication only
            # this attempt owns the socket, including while its writes are blocked.
            if ws is not None and self._ws is not ws:
                try:
                    await ws.close()
                except Exception as close_error:
                    log.debug(f"Closing the cancelled socket raised: {close_error!r}")
            raise
        except Exception as e:
            # Catch everything: a connect-time failure must never kill the
            # reconnect loop. Enumerating exception types here has failed
            # twice: ConnectionError/OSError missed websockets'
            # InvalidHandshake (MOT-3931), and that in turn missed
            # InvalidMessage, raised when the engine-boot listener race
            # surfaces through iii-network's accept-then-dial as an EOF
            # between TCP connect and the WS 101 (MOT-3966): the exception
            # escaped, the connect task died silently, and the worker stayed
            # a zombie with zero retries. CancelledError is BaseException,
            # so shutdown cancellation still propagates.
            log.warning(f"Connection failed: {type(e).__name__}: {e}")
            if ws is not None:
                # The socket failed after the handshake, before the receive
                # loop started (e.g. a proxy reload closed it while the
                # queued frames were flushed). Keeping it in `_ws` would end
                # the reconnect loop (`while not self._ws`) with no receiver:
                # the same zombie as iii-hq/iii#2180.
                if self._ws is ws:
                    self._ws = None
                if self._fatal_error is None:
                    self._set_connection_state("disconnected")
                try:
                    await ws.close()
                except Exception as close_error:
                    log.debug(f"Closing the failed socket raised: {close_error!r}")
            if self._running:
                self._schedule_reconnect()

    async def _recover_setup_rejection(self, ws: ClientConnection) -> None:
        # Inspect only the failed socket, never dispatch frames or wait for a
        # hello on healthy connections. Bound both wait time and buffered work.
        loop = asyncio.get_running_loop()
        deadline = loop.time() + 0.1
        try:
            for _ in range(16):
                raw = await asyncio.wait_for(ws.recv(), deadline - loop.time())
                try:
                    data = json.loads(raw)
                except (ValueError, UnicodeError):
                    continue
                if isinstance(data, dict) and data.get("type") == MessageType.REGISTRATION_REJECTED.value:
                    if not data.get("function_id") or (
                        data.get("code") not in _FUNCTION_REJECTIONS and "publication_id" not in data
                    ):
                        self._handle_registration_rejected(data)
                        return

        except Exception as error:
            log.debug("No terminal registration rejection recovered: %r", error)

    def _schedule_reconnect(self) -> None:
        if not self._reconnect_task or self._reconnect_task.done():
            self._reconnect_task = asyncio.create_task(self._reconnect_loop())

    async def _reconnect_loop(self) -> None:
        config = self._reconnection_config
        while self._running and not self._ws:
            if (
                config.max_retries != -1
                and self._reconnect_attempt >= config.max_retries
            ):
                self._policy_changed.set()
                self._set_connection_state("failed")
                log.error(
                    f"Max reconnection retries ({config.max_retries}) reached, giving up"
                )
                return

            exponential_delay = config.initial_delay_ms * (
                config.backoff_multiplier**self._reconnect_attempt
            )
            capped_delay = min(exponential_delay, config.max_delay_ms)
            jitter = capped_delay * config.jitter_factor * (2 * random.random() - 1)
            delay_ms = max(0, capped_delay + jitter)

            self._set_connection_state("reconnecting")
            log.debug(
                f"Reconnecting in {delay_ms:.0f}ms (attempt {self._reconnect_attempt + 1})"
            )

            await asyncio.sleep(delay_ms / 1000.0)
            self._reconnect_attempt += 1
            await self._do_connect()

    def _warn_if_no_hello(self, epoch: int) -> None:
        if self._connection_epoch == epoch and self._is_open() and not self._registered_on_connection:
            log.warning(
                "the engine sent no WorkerRegistered within %ds of the connection; "
                "functions stay unregistered until it does",
                int(_HELLO_WARN_AFTER_S),
            )
            self._hello_overdue = True
            self._flush_queue()

    async def _on_connected(self, ws: ClientConnection, metadata: dict[str, Any]) -> None:
        self._connection_epoch += 1
        self._registered_on_connection = False
        self._hello_overdue = False
        self._start_sends = []
        asyncio.get_running_loop().call_later(_HELLO_WARN_AFTER_S, self._warn_if_no_hello, self._connection_epoch)
        self._publications.clear()
        self._effective_functions.clear()
        # The engine answers the observes of this connection only.
        self._observe_sent.clear()
        # Reconnect: present the previous engine-assigned identity BEFORE the
        # registration replay so the engine retires the old connection and the
        # replay lands on a clean slate instead of racing its cleanup. The
        # token proves we ARE that worker (ids alone are publicly listable).
        if self._worker_id:
            reattach: dict[str, Any] = {
                "type": MessageType.REATTACH.value,
                "previous_worker_id": self._worker_id,
            }
            if self._reattach_token:
                reattach["reattach_token"] = self._reattach_token
            await self._send_json(ws, self._prepare_json(reattach))
        # Until the identity is on the wire, concurrent application sends must
        # queue instead of overtaking it on this socket.
        await self._register_worker_metadata(ws, metadata)
        self._socket_namespace = cast(str | None, metadata.get("namespace")) or "default"
        self._ws = ws
        # The functions are registered once this connection's `WorkerRegistered`
        # arrives (_on_engine_features), each once, with the identity it
        # negotiates. The queue follows them: a call can make the engine call a
        # function of this worker.
        self._receiver_task = asyncio.create_task(self._receive_loop())
        self._set_connection_state("connected")
        # Reset the backoff only once setup succeeded: a failure inside
        # _on_connected counts as an attempt (and against max_retries). A
        # connection that closes after setup restarts the backoff, as in the
        # Node SDK.
        self._reconnect_attempt = 0

    async def _receive_loop(self) -> None:
        ws = self._ws
        if not ws:
            return
        try:
            async for msg in ws:
                if self._ws is not ws:
                    return  # A previous socket cannot settle this socket's publications.
                try:
                    await self._handle_message(msg)
                except Exception:
                    # One bad frame must not end the loop: the socket would stay
                    # open with nobody reading it, so the worker keeps reporting
                    # `connected` while it never answers again. The Node SDK
                    # logs and drops unparseable frames; this also contains
                    # errors raised while dispatching a parsed message.
                    log.exception("Failed to handle incoming message")
        except websockets.ConnectionClosed:
            pass
        # Reached on every close. A normal close (1000/1001, e.g. an engine
        # restart seen through a reverse proxy) ends `async for` quietly,
        # because websockets swallows ConnectionClosedOK; an abnormal one
        # raises ConnectionClosed above (iii-hq/iii#2180). Not a `finally`:
        # shutdown cancels this task and must still find `_ws` to close it.
        if self._ws is not ws:
            # A stale loop: shutdown or a newer connection already owns `_ws`.
            log.debug("Stale connection closed")
            return
        self._ws = None
        # Local dispatch and the active observer sets survive; what was sent on
        # this connection is replayed on the next one.
        self._registered_on_connection = False
        self._publications.clear()
        self._effective_functions.clear()
        self._policy_changed.set()
        # INFO with the close code: a proxy-initiated close (e.g. 1001 on a
        # reload) followed by a reconnect should be visible without debug logs.
        log.info(
            f"Connection closed (code={getattr(ws, 'close_code', None)}, "
            f"reason={getattr(ws, 'close_reason', None)!r})"
        )
        # A fatal registration rejection already set the terminal `failed`
        # state and cleared `_running`; the socket close it causes must not
        # regress the state back to `disconnected`.
        if self._fatal_error is None:
            self._set_connection_state("disconnected")
        if self._running:
            self._schedule_reconnect()

    # Message handling

    def _to_dict(self, msg: Any) -> dict[str, Any]:
        if isinstance(msg, dict):
            return msg
        if hasattr(msg, "model_dump"):
            data: dict[str, Any] = msg.model_dump(by_alias=True, exclude_none=True)
            if "type" in data and hasattr(data["type"], "value"):
                data["type"] = data["type"].value
            if (
                isinstance(msg, InvocationResultMessage)
                and "result" in msg.model_fields_set
            ):
                data.setdefault("result", None)
            return data
        return {"data": msg}

    def _prepare_json(self, msg: Any) -> str:
        data = self._to_dict(msg)
        payload = _wire_json.dumps(data)
        size = len(payload.encode("utf-8"))
        if size <= _MAX_JSON_OUTBOUND_BYTES:
            return payload
        invocation_id = data.get("invocation_id")
        function_id = data.get("function_id")
        correlated_call = (
            data.get("type") == MessageType.INVOKE_FUNCTION.value
            and isinstance(invocation_id, str)
        )
        error = InvocationError(
            code="payload_too_large",
            invocation_id=invocation_id if correlated_call else None,
            function_id=(
                function_id if correlated_call and isinstance(function_id, str) else None
            ),
            message=(
                f"Serialized JSON envelope is {size} bytes; limit is "
                f"{_MAX_JSON_OUTBOUND_BYTES} bytes. Use streams for larger payloads: "
                "https://iii.dev/docs/creating-workers/streaming#payload-size"
            ),
        )
        if data.get("type") == MessageType.INVOCATION_RESULT.value:
            answer: dict[str, Any] = {
                "type": MessageType.INVOCATION_RESULT.value,
                "invocation_id": data.get("invocation_id"),
                "function_id": data.get("function_id"),
                "error": {"code": error.code, "message": error.message},
            }
            # Not the handler's outcome, so it activates no observer: to an
            # engine with observe.v2 it says `delivered` when the deliver hook
            # delivered the call, and `matched: []` otherwise, whatever the
            # function's hooks. An engine without observe.v2 gets the bare error.
            if FEATURE_OBSERVE_V2 in self._engine_features:
                if data.get("delivered") is True:
                    answer["delivered"] = True
                else:
                    answer["matched"] = []
            fallback = _wire_json.dumps(answer)
            if len(fallback.encode("utf-8")) <= _MAX_JSON_OUTBOUND_BYTES:
                return fallback
        raise error

    async def _send_json(self, ws: ClientConnection, payload: str) -> None:
        """Send a JSON message as one frame or a sequence of fragments."""
        encoded = payload.encode("utf-8")
        log.debug("Send JSON envelope: %d bytes", len(encoded))
        if len(encoded) <= _MAX_JSON_FRAME_BYTES:
            await ws.send(payload)
        else:
            started = False

            def fragments() -> Iterator[str]:
                nonlocal started
                parts = iter(_json_fragments(encoded))
                try:
                    first = next(parts)
                except StopIteration:
                    return
                # websockets consumes the iterable only after waiting for any
                # previous fragmented send, so this marks this message itself.
                started = True
                yield first
                yield from parts

            try:
                await ws.send(fragments())
            except asyncio.CancelledError:
                protocol = getattr(ws, "protocol", None)
                incomplete = getattr(protocol, "expect_continuation_frame", False)
                if started and incomplete:
                    # Only this message may leave this flag true: another send
                    # cannot start until websockets completes the current one.
                    # Abort to avoid leaving an OPEN connection mid-message.
                    transport = getattr(ws, "transport", None)
                    if transport is not None:
                        transport.abort()
                raise

    async def _send(self, msg: Any) -> None:
        """SDK loop: writes a call or an answer after this connection's
        registrations. Until they are out, or while disconnected, it is queued."""
        data = self._to_dict(msg)
        payload = self._prepare_json(data)
        waited_epoch: int | None = None
        while self._ws and self._ws.state.name == "OPEN":
            if not self._registered_on_connection and not self._hello_overdue:
                break
            if self._start_sends:
                await self._start_written()
                continue
            if not self._needs_registration(data) or waited_epoch == self._connection_epoch:
                await self._send_json(self._ws, payload)
                return
            # A call to a function of this worker goes out after the
            # registration (sent now if only scheduled) and the frames before it.
            function_id = data.get("function_id")
            target = self._functions.get(function_id) if isinstance(function_id, str) else None
            if target is not None:
                state = cast(FunctionObservers, target.observe)
                if self._connection_epoch not in (state.sent_epoch, state.released_epoch):
                    self._sync_registration(cast(str, function_id))
            waited_epoch = self._connection_epoch
            if self._frame_sends:
                await asyncio.wait(list(self._frame_sends))
        self._queue_frame(json.loads(payload), next(self._order))

    async def _start_written(self) -> None:
        while self._start_sends:
            await asyncio.wait(self._start_sends)
            self._start_sends = [send for send in self._start_sends if not send.done()]

    def _queue_frame(self, data: dict[str, Any], order: int) -> None:
        # A frame that waits only for the hello of an open connection is not dropped.
        if len(self._queue) >= MAX_QUEUE_SIZE and not self._is_open():
            log.warning("Message queue full, dropping oldest message")
            self._queue.pop(0)
        frame = _QueuedFrame(data)
        frame._order = order
        self._queue.append(frame)

    def _needs_registration(self, frame: dict[str, Any]) -> bool:
        """A call that goes out after the last registrations of this worker:
        one to its own function, or through an observer."""
        if frame.get("type") != MessageType.INVOKE_FUNCTION.value:
            return False
        if frame.get("activation") is not None:
            return True
        function_id = frame.get("function_id")
        if not isinstance(function_id, str) or (
            function_id not in self._functions and function_id not in self._effective_functions
        ):
            return False
        return (frame.get("namespace") or "default") == self._socket_namespace

    def _flush_queue(self) -> None:
        """SDK loop: sends what waited for this connection's registrations, and
        its observes, in the order the worker made them. Without a hello the
        observe frames stay: only it tells whether the engine takes them."""
        if not self._is_open():
            return
        observes = self._registered_on_connection and FEATURE_OBSERVE_V1 in self._engine_features
        waiting: list[_QueuedFrame | ObserverHandle] = [*self._queue, *(self._held_observers() if observes else [])]
        waiting.sort(key=lambda item: item._order)
        self._queue = []
        for index, item in enumerate(waiting):
            if isinstance(item, ObserverHandle):
                self._send_observe(item)
                continue
            if item.get("type") in _OBSERVE_FAMILY and not observes:
                if not self._registered_on_connection:
                    self._queue.append(item)
                continue
            if self._caller_gone(item):
                continue
            failed = self._held_frame_failed(item)
            try:
                send = self._send_frame(self._prepare_json(item), failed)
            except InvocationError as error:
                log.warning("Queued JSON rejected: %s", error)
                failed(error)
                continue
            if send is None:  # closed: the next connection sends the rest
                self._queue.extend(rest for rest in waiting[index:] if isinstance(rest, _QueuedFrame))
                break
            invocation_id = item.get("invocation_id")
            if item.get("type") == MessageType.INVOKE_FUNCTION.value and isinstance(invocation_id, str):
                self._track_held_send(invocation_id, send)
        self._start_sends = list(self._frame_sends)

    def _track_held_send(self, invocation_id: str, send: asyncio.Future[None]) -> None:
        self._held_sends[invocation_id] = send

        def done(_: asyncio.Future[None]) -> None:
            if self._held_sends.get(invocation_id) is send:
                del self._held_sends[invocation_id]

        send.add_done_callback(done)

    def _caller_gone(self, frame: dict[str, Any]) -> bool:
        """A queued call whose caller stopped waiting (timeout, cancel): it is
        not sent late."""
        invocation_id = frame.get("invocation_id")
        return (
            frame.get("type") == MessageType.INVOKE_FUNCTION.value
            and isinstance(invocation_id, str) and invocation_id not in self._pending
        )

    def _held_frame_failed(self, frame: _QueuedFrame) -> Callable[[BaseException], None]:
        def failed(error: BaseException) -> None:
            if isinstance(error, websockets.ConnectionClosed):
                self._queue.append(frame)  # the next connection sends it after its hello
                return
            invocation_id = frame.get("invocation_id")
            pending_call = self._pending.pop(invocation_id, None) if isinstance(invocation_id, str) else None
            if pending_call and not pending_call.future.done():
                pending_call.future.set_exception(error)

        return failed

    @staticmethod
    def _log_task_exception(task: asyncio.Task[Any], details: bool = True) -> None:
        if task.cancelled():
            return
        exc = task.exception()
        if exc:
            if isinstance(exc, _TraceContextError) and exc.__cause__:
                exc = exc.__cause__
            log.error(f"Error in fire-and-forget send: {exc if details else _error_type(exc)}")

    async def _handle_message(self, raw: str | bytes) -> None:
        data = json.loads(raw if isinstance(raw, str) else raw.decode())
        msg_type = data.get("type")
        log.debug(f"Recv: {msg_type}")

        if "publication_id" in data and (
            msg_type == MessageType.FUNCTION_REGISTERED.value
            or (msg_type == MessageType.REGISTRATION_REJECTED.value and data.get("function_id"))
        ):
            token = data["publication_id"]
            if not isinstance(token, str) or token not in self._publications:
                return  # Malformed or retired receipt, not even a legacy bare-ID outcome.

        if msg_type == MessageType.INVOCATION_RESULT.value:
            self._handle_result(
                data.get("invocation_id", ""),
                data.get("result"),
                data.get("error"),
            )
        elif msg_type == MessageType.INVOKE_FUNCTION.value:
            asyncio.create_task(
                self._handle_invoke(
                    data.get("invocation_id"),
                    data.get("function_id", ""),
                    data.get("data"),
                    data.get("traceparent"),
                    data.get("baggage"),
                    data.get("metadata"),
                    fx_scope=_FxScope(self, self._ws, data["fx_context"]) if "fx_context" in data else None,
                    publication_id=data.get("publication_id", _MISSING),
                    namespace=data.get("namespace"),
                    caller=decode_caller(data.get("caller")),
                    observe_depth=decode_observe_depth(data.get("observe_depth")),
                    activation=decode_activation(data.get("activation")),
                )
            )
        elif msg_type == MessageType.FUNCTION_REGISTERED.value:
            registered = FunctionRegisteredMessage.model_validate(data)
            self._warn_legacy_views(registered.observers)
            self._confirm_function_registration(registered)
        elif msg_type == MessageType.OBSERVER_ADDED.value:
            added = ObserverAddedMessage.model_validate(data)
            self._warn_legacy_views([added.observer])
            state = self._observe_state(added.function_id, wire=True)
            if state is not None and state.sent_epoch != self._connection_epoch:
                # An observer of a registration this connection withdrew: no hook runs, no ack goes out.
                log.debug("observeradded for a withdrawn registration of %r ignored", added.function_id)
            elif state is not None:
                state.on_observer_added(added.namespace, added.revision, added.observer)
        elif msg_type == MessageType.OBSERVER_REMOVED.value:
            removed = ObserverRemovedMessage.model_validate(data)
            state = self._observe_state(removed.function_id, wire=True)
            if state is not None:
                state.on_observer_removed(removed.revision, removed.id)
        elif msg_type == MessageType.OBSERVE_RESULT.value:
            result = ObserveResultMessage.model_validate(data)
            if result.warnings:
                log.warning("Observer %s: %s", result.id, "; ".join(result.warnings))
            self._on_observe_result(result.id, result.state, result.error.model_dump() if result.error else None)
        elif msg_type == MessageType.OBSERVER_STATE_CHANGED.value:
            changed = ObserverStateChangedMessage.model_validate(data)
            self._on_observer_state_changed(
                changed.id, changed.state, changed.reason.model_dump() if changed.reason else None
            )
        elif msg_type == MessageType.WORKER_REGISTERED.value:
            worker = WorkerRegisteredMessage.model_validate(data)
            self._worker_id = worker.worker_id
            self._reattach_token = worker.reattach_token
            log.debug(f"Worker registered with ID: {worker.worker_id}")
            self._on_engine_features(worker.features or [])
        elif msg_type == MessageType.REGISTRATION_REJECTED.value:
            self._handle_registration_rejected(data)

    def _receipt_entry(
        self, function_id: str, namespace: str, token: str | None,
    ) -> RemoteFunctionData | None:
        if not function_id or namespace != self._socket_namespace:
            return None
        if self._registered_on_connection and FEATURE_FX_PUBLICATION_V1 in self._engine_features:
            entry = self._publications.get(token) if token is not None else None
            if entry is None or self._functions.get(entry.message.id) is not entry:
                return None
            state = cast(FunctionObservers, entry.observe)
            if state.publication_id != token or state.effective_id not in (None, function_id):
                return None
        else:
            # Bare legacy receipts serve ordinary registrations only.
            entry = self._functions.get(function_id)
            if token is not None or entry is None or entry.needs_fx_function_policy:
                return None
            state = cast(FunctionObservers, entry.observe)
        if state.sent_epoch != self._connection_epoch:
            return None
        return entry

    def _confirm_function_registration(self, registered: FunctionRegisteredMessage) -> None:
        entry = self._receipt_entry(registered.id, registered.namespace, registered.publication_id)
        if entry is None or entry.message.invocation is not None:
            return
        state = cast(FunctionObservers, entry.observe)
        if registered.publication_id is not None:
            state.effective_id = registered.id
            self._effective_functions[registered.id] = entry
        state.on_function_registered(
            registered.namespace, registered.revision, registered.local_dispatch,
            registered.observers, self._connection_epoch,
        )
        self._policy_changed.set()
        self._reporter.flush()

    def _reject_function_registration(self, rejected: RegistrationRejectedMessage, function_id: str) -> None:
        entry = self._receipt_entry(function_id, rejected.namespace, rejected.publication_id)
        if entry is not None:
            state = cast(FunctionObservers, entry.observe)
            if entry.needs_fx_function_policy:
                state.policy_rejection = (self._connection_epoch, rejected.code)
            state.on_registration_rejected(self._connection_epoch)
            self._policy_changed.set()

    def _handle_registration_rejected(self, data: dict[str, Any]) -> None:
        """Handle a ``registrationrejected`` push from the engine.

        Codes with different semantics arrive here:

        * ``FUNCTION_NAMESPACE_CONFLICT`` -- another live worker already exports
          this one function id. Only that registration is refused; the engine
          keeps the connection open and this worker keeps serving everything
          else. Non-fatal: log and continue.
        * ``INVALID_ARGS_FORMAT``, ``INVALID_FUNCTION_POLICY``, ``UNSUPPORTED``
          -- the engine refused one function's registration (invalid schema
          or policy, or an unsupported option). Non-fatal, like the above.
        * ``WORKER_NAMESPACE_CONFLICT`` -- another live worker already holds this
          ``(namespace, worker_name)``. The engine closes the connection. Fatal:
          stop and do NOT reconnect. Any unknown code is treated as fatal too.
        """
        rejected = RegistrationRejectedMessage.model_validate(data)
        code = rejected.code

        if rejected.function_id and (
            code in _FUNCTION_REJECTIONS or rejected.publication_id is not None
            or (self._registered_on_connection and FEATURE_FX_PUBLICATION_V1 in self._engine_features)
        ):
            function_id = rejected.function_id
            self._reject_function_registration(rejected, function_id)
            if code == "FUNCTION_NAMESPACE_CONFLICT":
                log.warning(
                    "Function registration rejected (%s): namespace=%r "
                    "function_id=%r already owned by worker %r. Skipping that "
                    "function; the worker keeps serving its other exports.",
                    code,
                    rejected.namespace,
                    function_id,
                    rejected.owner_worker_id,
                )
            else:
                log.error(
                    "Function registration rejected (%s): namespace=%r function_id=%r. Skipping that "
                    "function; the worker keeps serving its other exports.",
                    code,
                    rejected.namespace,
                    function_id,
                )
            return

        error = RegistrationRejectedError(
            code=code,
            namespace=rejected.namespace,
            worker_name=rejected.worker_name or "",
            owner_worker_id=rejected.owner_worker_id,
        )
        log.error(
            "Worker registration rejected (%s): namespace=%r worker_name=%r "
            "owner_worker_id=%r. Fatal; not reconnecting.",
            error.code,
            error.namespace,
            error.worker_name,
            error.owner_worker_id,
        )
        self._fatal_error = error
        # Stop first so the receive loop's ConnectionClosed handler (and any
        # pending reconnect loop) sees `_running is False` and gives up.
        self._running = False
        reconnect = self._reconnect_task
        if reconnect and reconnect is not asyncio.current_task() and not reconnect.done():
            reconnect.cancel()
        self._policy_changed.set()
        self._set_connection_state("failed")
        # Fail in-flight invocations; they will never resolve on a dead link.
        for invocation_id, pending in list(self._pending.items()):
            if not pending.future.done():
                pending.future.set_exception(error)
        self._pending.clear()
        if self._ws:
            asyncio.create_task(self._ws.close())

    # observe: connection and engine state

    def _wire_entry(self, function_id: str) -> RemoteFunctionData | None:
        entry = self._effective_functions.get(function_id)
        if entry is not None:
            return entry if self._functions.get(entry.message.id) is entry else None
        return self._functions.get(function_id)

    def _observe_state(self, function_id: str, *, wire: bool = False) -> FunctionObservers | None:
        fn = self._wire_entry(function_id) if wire else self._functions.get(function_id)
        state = fn.observe if fn is not None else None
        return state if isinstance(state, FunctionObservers) else None

    def _is_open(self) -> bool:
        return self._ws is not None and self._ws.state.name == "OPEN"

    def _observe_online(self) -> bool:
        """Connected to an engine that advertised ``observe.v1``."""
        return self._is_open() and self._registered_on_connection and FEATURE_OBSERVE_V1 in self._engine_features

    def _delivers_v2(self) -> bool:
        """This connection's engine advertised ``observe.v2``: the host runs
        its functions' match and deliver hooks for its routed calls, and
        reports carry ``output_is_input``."""
        return self._registered_on_connection and FEATURE_OBSERVE_V2 in self._engine_features

    def _on_engine_features(self, features: list[str]) -> None:
        """``WorkerRegistered`` told this connection what the engine supports.

        The functions are registered now, each once on this connection, then
        the frames that waited for it go out in the order they were made. With
        ``observe.v1`` the observers are sent among them and held reports
        flushed; without it ``observe()`` fails with
        ``UNSUPPORTED``, observer hooks are inactive, and held observe frames
        are dropped. With ``observe.v2`` the functions that need it are
        registered; without it they stay unregistered, each logged
        ``UNSUPPORTED`` once.
        """
        self._engine_features = frozenset(features)
        self._registered_on_connection = True
        self._policy_changed.set()
        for function_id in list(self._functions):
            self._sync_registration(function_id)
        self._schedule_hook_id_check()
        self._flush_queue()
        if FEATURE_OBSERVE_V1 in self._engine_features:
            self._reporter.flush()
            return
        for handle in self._held_observers():
            handle._set_state("error", _UNSUPPORTED_REASON)
        for function_id in list(self._functions):
            if self._has_observer_hooks(function_id):
                self._warn_hooks_inactive(function_id)
        self._reporter.clear()

    def _held_observers(self) -> list[ObserverHandle]:
        """The handles replayed on a connection: every handle that holds its
        id, except those the engine refused (an ``error`` answer is final)."""
        with self._observers_lock:
            return [handle for handle in self._observers.values() if not handle._refused]

    def _has_observer_hooks(self, function_id: str) -> bool:
        return (
            self._worker_added is not None
            or self._worker_removed is not None
            or function_id in self._added_hooks
            or function_id in self._removed_hooks
            or function_id in self._match_hooks
        )

    def _warn_hooks_inactive(self, function_id: str) -> None:
        if function_id in self._hooks_inactive_warned:
            return
        self._hooks_inactive_warned.add(function_id)
        log.warning(
            "Function %r has observer hooks, but the engine does not support observe (observe.v1): "
            "its observer hooks are inactive.",
            function_id,
        )

    def _schedule_hook_id_check(self) -> None:
        """SDK loop: names the hook ids this worker has not registered
        ``_hook_id_check_delay_s`` from now, once the connection is registered.
        A later call pushes the check back, so it runs after the setup code
        that sets hooks and registers functions."""
        if not self._registered_on_connection:
            return  # this connection's WorkerRegistered schedules it
        if self._hook_id_check is not None:
            self._hook_id_check.cancel()
        self._hook_id_check = self._loop.call_later(self._hook_id_check_delay_s, self._warn_unregistered_hook_ids)

    def _hook_set_by_id(self) -> None:
        """A hook was set by function id (any thread): the unregistered-id check runs after it."""
        try:
            self._loop.call_soon_threadsafe(self._schedule_hook_id_check)
        except RuntimeError:
            pass  # shut down

    def _warn_unregistered_hook_ids(self) -> None:
        """Once per id: observer hooks set by id for a function this worker has not registered."""
        self._hook_id_check = None
        ids = set(self._added_hooks) | set(self._removed_hooks) | set(self._match_hooks) | set(self._deliver_hooks)
        for function_id in sorted(ids - set(self._functions) - self._hook_ids_warned):
            self._hook_ids_warned.add(function_id)
            log.warning(
                "Observer hooks are set for %r, which this worker has not registered; check the function id.",
                function_id,
            )

    # registration: what an engine without observe.v2 cannot host waits or stays out

    def _needs_v2(self, function_id: str, data: RemoteFunctionData) -> bool:
        """``args_format``, ``private``, ``observable=False``, an
        ``on_observation_match`` or an ``on_observation_deliver``: the function needs
        an engine with ``observe.v2`` (decision 18)."""
        return data.needs_v2 or function_id in self._match_hooks or function_id in self._deliver_hooks

    def _schedule_registration(self, function_id: str, data: RemoteFunctionData | None = None) -> None:
        try:
            self._loop.call_soon_threadsafe(self._sync_registration, function_id, data)
        except RuntimeError:
            pass  # shut down

    def _schedule_withdrawal(self, function_id: str, data: RemoteFunctionData) -> None:
        try:
            self._loop.call_soon_threadsafe(self._withdraw, function_id, data)
        except RuntimeError:
            pass  # shut down

    def _withdraw(self, function_id: str, data: RemoteFunctionData) -> None:
        """SDK loop: ``unregisterfunction`` for ``data``, a registration taken
        back. It goes only when ``data`` went out on this connection and no
        later registration of the id did: one never sent here is not on the
        engine (it dropped the previous connection's functions), and a later
        one already replaced it there (a re-claim by the same worker), which a
        withdrawal would remove. A closed connection sends nothing."""
        self._policy_changed.set()  # A captured registration may have been removed.
        epoch = self._connection_epoch
        state = cast(FunctionObservers, data.observe)
        if state.publication_id is not None:
            self._publications.pop(state.publication_id, None)
        if state.effective_id is not None and self._effective_functions.get(state.effective_id) is data:
            del self._effective_functions[state.effective_id]
        if state.sent_epoch != epoch:
            return
        later = self._functions.get(function_id)
        if later is not None and cast(FunctionObservers, later.observe).sent_epoch == epoch:
            return
        self._send_frame(self._prepare_json(UnregisterFunctionMessage(id=function_id)))

    def _missing_policy_feature(self, function_id: str, data: RemoteFunctionData) -> str | None:
        for feature in (FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_OBSERVE_V1, FEATURE_FX_PUBLICATION_V1):
            if feature not in self._engine_features:
                return feature
        if self._needs_v2(function_id, data) and FEATURE_OBSERVE_V2 not in self._engine_features:
            return FEATURE_OBSERVE_V2
        return None

    def _sync_registration(self, function_id: str, data_of: RemoteFunctionData | None = None) -> None:
        """SDK loop: sends a function's ``registerfunction`` on the current
        connection when it may go, and keeps a function that needs
        ``observe.v2`` or ``fx.function-policy.v1`` off an engine without
        that capability, released there (no local dispatch, no observers). ``data_of``: the registration that scheduled
        it; a later one of the same id has its own.

        Nothing goes out before this connection's ``WorkerRegistered``: then
        each function goes out once, with a ``publication_id`` if (and only
        if) this engine negotiated ``fx.publication.v1``."""
        data = self._functions.get(function_id)
        if data is None or (data_of is not None and data is not data_of) or not self._is_open():
            return  # replayed on the next connection
        if not self._registered_on_connection:
            return  # sent from this connection's WorkerRegistered (_on_engine_features)
        state = cast(FunctionObservers, data.observe)
        epoch = self._connection_epoch
        if data.needs_fx_function_policy:
            if state.released_epoch == epoch:
                return  # A refused publication is not retried on this connection.
            missing = self._missing_policy_feature(function_id, data)
            if missing is not None:
                if state.sent_epoch == epoch:
                    self._send_frame(self._prepare_json(UnregisterFunctionMessage(id=function_id)))
                state.on_registration_rejected(epoch)
                self._policy_changed.set()
                log.error(
                    "Function %r needs %s (UNSUPPORTED): it stays unregistered. Upgrade the engine.",
                    function_id, missing,
                )
                return
        if not self._needs_v2(function_id, data) or FEATURE_OBSERVE_V2 in self._engine_features:
            negotiated = FEATURE_FX_PUBLICATION_V1 in self._engine_features
            if negotiated and state.released_epoch == epoch:
                return
            if state.sent_epoch != epoch:
                message = data.message
                token = str(uuid.uuid4()) if negotiated else None
                if token is not None:
                    message = message.model_copy(update={"publication_id": token})

                def failed(_error: BaseException) -> None:
                    if self._connection_epoch == epoch and data.needs_fx_function_policy:
                        state.policy_rejection = (epoch, "NOT_CONNECTED")
                        self._policy_changed.set()

                if self._send_frame(self._prepare_json(message), on_failure=failed) is not None:
                    state.sent_epoch = epoch
                    state.effective_id = None
                    state.publication_id = token
                    if token is not None:
                        self._publications[token] = data
            return
        if function_id not in self._unsupported_warned:
            self._unsupported_warned.add(function_id)
            log.error(
                "Function %r needs observe.v2 (args_format, private, observable=False, on_observation_match or "
                "on_observation_deliver), "
                "which the engine does not support (UNSUPPORTED): it stays unregistered. Upgrade the engine to "
                "0.26 or later.",
                function_id,
            )
        if state.sent_epoch == epoch:
            # Registered as a plain function before it set on_observation_match or on_observation_deliver.
            self._send_frame(self._prepare_json(UnregisterFunctionMessage(id=function_id)))
        if state.released_epoch != epoch:
            # Unregistered on this connection: no local dispatch, no observers,
            # also when an earlier engine had registered it.
            state.on_registration_rejected(epoch)

    def _on_observe_result(self, observer_id: str, wire_state: str, error: dict[str, Any] | None) -> None:
        """SDK loop: an ``observeresult`` answers the oldest ``observe`` of the
        id sent on this connection that has no answer yet. The handles listed
        before it are disposed ones, which hear nothing more.

        ``error`` is a refusal, whether it answers the handle's first
        ``observe`` or a replay: the engine stores nothing for a refused
        ``observe`` and disposes an observer in ``error`` as it answers its
        replay, so it holds no observer for the handle and the answer is
        final. The handle leaves the id's list, is not replayed, and its
        dispose() sends no ``unobserve``."""
        listed = self._observe_sent.get(observer_id)
        if not listed:
            return
        for position, handle in enumerate(listed):
            if not handle._answered:
                break
        else:
            return  # every observe of the id sent here has its answer
        handle._answered = True
        del listed[:position]
        state = to_observer_state(wire_state)
        if state == "error":
            with self._observers_lock:
                handle._refused = True
                listed.remove(handle)
                if not listed:
                    del self._observe_sent[observer_id]
        self._apply_observer_state(handle, wire_state, error)

    def _on_observer_state_changed(self, observer_id: str, wire_state: str, reason: dict[str, Any] | None) -> None:
        """SDK loop: an ``observerstatechanged`` is about the newest handle of
        the id whose ``observeresult`` arrived on this connection. One that
        arrives before any answer is dropped: a reattached connection hears
        its observers resume before their replays are answered, and each
        replay's answer carries the current state."""
        listed = self._observe_sent.get(observer_id)
        if not listed:
            return
        handle = next((h for h in reversed(listed) if h._answered), None)
        if handle is not None:
            self._apply_observer_state(handle, wire_state, reason)

    def _apply_observer_state(self, handle: ObserverHandle, wire_state: str, reason: dict[str, Any] | None) -> None:
        state = to_observer_state(wire_state)
        body = decode_error(reason)
        if state == "disposed":
            listed = self._observe_sent.get(handle.id)
            if listed is not None and handle in listed:
                listed.remove(handle)
                if not listed:
                    del self._observe_sent[handle.id]
            epoch = self._connection_epoch
            with self._observers_lock:
                # Disposed while this worker was away past the grace period:
                # an observer without counters is observed again, as a new one
                # with the same id (E17), once per connection. Resetting the
                # counters of one with them is what decision 56 forbids.
                again = (
                    body is not None
                    and body["code"] == "OBSERVER_DISCONNECTED"
                    and handle._message.max_fires is None
                    and handle._message.expires_in_ms is None
                    and self._observers.get(handle.id) is handle
                    and not handle._refused
                    and handle._state != "error"
                    and handle._observed_again_epoch != epoch
                )
                if not again:
                    # The engine disposed it: the id is free, nothing is
                    # replayed, and its dispose() sends no unobserve.
                    handle._engine_disposed = True
                    if self._observers.get(handle.id) is handle:
                        del self._observers[handle.id]
            if again:
                log.warning(
                    "Observer %s: the engine disposed it while this worker was away past the grace period; "
                    "observing it again.",
                    handle.id,
                )
                handle._observed_again_epoch = epoch
                # The engine holds nothing for it until the observe below goes
                # out: a dispose() racing it sends an unobserve only if it did.
                handle._sent = False
                handle._sent_epoch = -1
                handle._set_state("pending")
                self._send_observe(handle)
                return
        handle._set_state(state, cast(ObserveReason, body) if body else None)

    def _warn_legacy_on(self) -> None:
        """Warns, once per client, that the connected engine lacks
        ``observe.capture`` and its legacy ``on`` semantics are deprecated."""
        if not self._legacy_on_warned:
            self._legacy_on_warned = True
            warnings.warn(LEGACY_ON_DEPRECATION, FutureWarning, stacklevel=3)

    def _warn_legacy_views(self, views: list[ObserverInfoWire]) -> None:
        """A view without ``fires_on`` fires as its legacy ``on`` says: warns once."""
        if any(view.fires_on is None for view in views):
            self._warn_legacy_on()

    def _observe_frame(self, message: ObserveMessage) -> Any:
        """The ``observe`` frame for this connection's engine. One without
        ``observe.capture`` (0.25, or an rc engine with ``observe.v2`` only)
        decides the outcomes that fire from ``source.on`` alone, so it gets the
        ``on`` that ``capture`` implies (initial observe and replay alike); the
        first such frame warns that this is deprecated. An engine with
        ``observe.capture`` never gets ``on``."""
        if FEATURE_OBSERVE_CAPTURE in self._engine_features:
            return message
        on = legacy_on(message.source.capture)
        if on is None:
            return message
        self._warn_legacy_on()
        frame = self._to_dict(message)
        frame["source"] = {**frame["source"], "on": on}
        return frame

    def _send_observe(self, handle: ObserverHandle) -> None:
        """SDK loop: sends (or replays) a held observer once per connection,
        when the socket is open, and lists it for its id's answers."""
        epoch = self._connection_epoch
        if handle._sent_epoch == epoch or handle._refused or self._observers.get(handle.id) is not handle:
            return
        if self._send_frame(self._prepare_json(self._observe_frame(handle._message))):
            handle._sent = True
            handle._sent_epoch = epoch
            handle._answered = False
            self._observe_sent.setdefault(handle.id, []).append(handle)

    def _after_observe(self, handle: ObserverHandle) -> None:
        """SDK loop: a new observer goes out now if this connection is registered."""
        if self._observers.get(handle.id) is not handle or not self._registered_on_connection or not self._is_open():
            return
        if FEATURE_OBSERVE_V1 in self._engine_features:
            self._send_observe(handle)
        else:
            handle._set_state("error", _UNSUPPORTED_REASON)

    def _dispose_observer(self, handle: ObserverHandle) -> None:
        """Any thread: the handle gives up its id at once. Its ``unobserve``
        is decided on the SDK loop, scheduled under the lock, so it goes out
        before the ``observe`` of a handle that takes the id next."""
        with self._observers_lock:
            if handle._disposed_by_worker:
                return  # a dispose() on another thread got here first
            handle._disposed_by_worker = True
            if self._observers.get(handle.id) is handle:
                del self._observers[handle.id]
            try:
                self._loop.call_soon_threadsafe(self._unobserve, handle, next(self._order))
            except RuntimeError:
                pass  # shut down: nothing more is sent

    def _unobserve(self, handle: ObserverHandle, order: int) -> None:
        """SDK loop: the ``unobserve`` of a disposed handle the engine may
        hold. Queued until the connection is registered, so it goes out before
        the ``observe`` of a later handle of the id; a reattach would otherwise
        keep the observer alive."""
        if not handle._sent or handle._engine_disposed or handle._refused:
            return
        frame = self._to_dict(UnobserveMessage(id=handle.id))
        if not self._is_open() or not self._registered_on_connection:
            self._queue_frame(frame, order)
        elif FEATURE_OBSERVE_V1 in self._engine_features:
            self._send_frame(self._prepare_json(frame))

    def _send_frame(
        self,
        data: str,
        on_failure: Callable[[BaseException], None] | None = None,
        on_sent: Callable[[], None] | None = None,
    ) -> asyncio.Future[None] | None:
        """SDK loop: schedules one prepared JSON frame when the socket is open.
        Its bytes count as unsent until the socket took them; ``on_failure``
        runs if the write fails, ``on_sent`` once it succeeded."""
        ws = self._ws
        if ws is None or ws.state.name != "OPEN":
            return None
        size = len(data.encode("utf-8", "surrogatepass"))
        self._inflight_bytes += size
        started = False

        async def send() -> None:
            nonlocal started
            started = True
            try:
                await self._send_json(ws, data)
            except Exception as error:
                if on_failure is not None:
                    on_failure(error)
                raise
            finally:
                self._inflight_bytes -= size
            if on_sent is not None:
                on_sent()

        def cancelled_before_it_ran(_: asyncio.Future[None]) -> None:
            if not started:  # send() never ran, nor its finally
                self._inflight_bytes -= size

        task = asyncio.ensure_future(send())
        self._frame_sends.add(task)
        task.add_done_callback(cancelled_before_it_ran)
        task.add_done_callback(self._frame_sends.discard)
        task.add_done_callback(self._background_done)
        return task

    def _unsent_bytes(self) -> int:
        """Frames handed to the socket but not written yet: sends still waiting,
        and what the transport buffers for a peer that does not read."""
        unsent = self._inflight_bytes
        ws = self._ws
        transport = getattr(ws, "transport", None) if ws is not None else None
        if transport is not None:
            try:
                unsent += transport.get_write_buffer_size()
            except Exception:
                pass
        return unsent

    def _spawn(self, coro: Coroutine[Any, Any, Any]) -> None:
        """SDK loop: runs a coroutine nobody awaits, keeping it alive until it ends."""
        task = asyncio.ensure_future(coro)
        self._background.add(task)
        task.add_done_callback(self._background_done)

    def _background_done(self, task: asyncio.Future[Any], details: bool = True) -> None:
        self._background.discard(task)
        if task.cancelled():
            return
        error = task.exception()
        if error is not None and not isinstance(error, websockets.ConnectionClosed):
            if isinstance(error, _TraceContextError) and error.__cause__ is not None:
                error = error.__cause__
            # A local call's error wraps the handler's: the type to name is the handler's.
            log.error("Error in background task: %s", error if details else _error_type(error.__cause__ or error))

    async def _on_sdk_loop(self, coro: Coroutine[Any, Any, TResult]) -> TResult:
        """Awaits a coroutine that must run on the SDK loop from any loop; the
        current context (invocation, OpenTelemetry) travels with it."""
        if asyncio.get_running_loop() is self._loop:
            return await coro
        return await asyncio.wrap_future(asyncio.run_coroutine_threadsafe(coro, self._loop))

    def _run_callback(self, callback: Callable[[], None]) -> None:
        """Runs a user callback on the callback thread, off the event loop."""
        try:
            self._callbacks.submit(callback)
        except RuntimeError:
            callback()  # shut down: deliver it here

    def _worker_name(self) -> str:
        # III_WORKER_NAME carries the orchestrator-assigned name (set by
        # iii compose for the workers it starts). The engine matches live
        # registrations by name, so that identity must win over a name
        # embedded in worker code.
        return os.environ.get("III_WORKER_NAME") or self._options.worker_name or f"{platform.node()}:{os.getpid()}"

    def _outgoing_observe_fields(self) -> tuple[dict[str, Any] | None, int | None]:
        """``caller`` and ``observe_depth`` an outgoing call carries from the
        current handler (engines with ``observe.v1`` only)."""
        cur = current_context()
        if cur is None or FEATURE_OBSERVE_V1 not in self._engine_features:
            return None, None
        return caller_for(cur), (cur.observe_depth or None)

    def _handle_result(self, invocation_id: str, result: Any, error: Any) -> None:
        pending = self._pending.pop(invocation_id, None)
        if not pending:
            log.debug(f"No pending invocation: {invocation_id}")
            return

        if pending.future.done():
            # The caller stopped waiting (its await was cancelled); settling a
            # done future raises InvalidStateError.
            log.debug(f"Dropping result for settled invocation: {invocation_id}")
            return

        if error:
            pending.future.set_exception(
                _wrap_wire_error(
                    error,
                    function_id=pending.function_id,
                    invocation_id=invocation_id,
                )
            )
        else:
            pending.future.set_result(result)

    def _inject_traceparent(self) -> str | None:
        from opentelemetry import context as otel_context
        from opentelemetry import propagate

        carrier: dict[str, str] = {}
        propagate.inject(carrier, context=otel_context.get_current())
        return carrier.get("traceparent")

    def _inject_baggage(self) -> str | None:
        from opentelemetry import context as otel_context
        from opentelemetry import propagate

        carrier: dict[str, str] = {}
        propagate.inject(carrier, context=otel_context.get_current())
        return carrier.get("baggage")

    @contextmanager
    def _execute_span(
        self,
        function_id: str,
        data: Any,
        traceparent: str | None,
        baggage: str | None,
        trace_payloads: Callable[[Any], bool] | None = None,
        trace_error_details: bool = True,
    ) -> Iterator[_SpanOutcome]:
        """The ``execute <fn>`` span around a handler, remote or local. The
        body sets ``outcome.result``; a raised exception is recorded and comes
        out as :class:`_TraceContextError` (its cause is the handler's error).
        The call's input and output are recorded on the span unless the
        process or the function's ``trace_payloads`` rule says no, and the
        text of its error unless ``trace_error_details`` is ``False``."""
        from opentelemetry import context as otel_context
        from opentelemetry import propagate, trace

        carrier: dict[str, str] = {}
        if traceparent:
            carrier["traceparent"] = traceparent
        if baggage:
            carrier["baggage"] = baggage
        parent_ctx = (
            propagate.extract(carrier) if carrier else otel_context.get_current()
        )
        tracer = trace.get_tracer("iii-python-sdk")

        from iii_helpers.observability import redact_and_truncate, resolve_max_bytes_from_env

        payload_max_bytes = resolve_max_bytes_from_env()

        # INTERNAL and named `execute` (not `call`): the engine already emits
        # the SERVER `call <fn>` span for this hop. Reusing that name would
        # duplicate an engine span under the worker's service. `execute` is
        # unique, so the worker handler span reads as a clean internal child
        # of the engine's call span (and is collapsible by a single rule).
        with tracer.start_as_current_span(
            f"execute {function_id}",
            context=parent_ctx,
            kind=trace.SpanKind.INTERNAL,
            # What leaves the body is recorded too, with the traceback of the handler's error.
            record_exception=trace_error_details,
            set_status_on_exception=trace_error_details,
        ) as span, _failure_types(span, trace_error_details, self._inject_traceparent):
            records = _records_payloads(span.is_recording(), _trace_payloads_enabled(), trace_payloads, data)
            if records:
                input_json, input_truncated = redact_and_truncate(data, payload_max_bytes)
                span.add_event(
                    "iii.invocation.input",
                    attributes={
                        "iii.payload.json": input_json,
                        "iii.payload.truncated": input_truncated,
                    },
                )
            outcome = _SpanOutcome()
            try:
                yield outcome
            except Exception as e:
                if records:
                    err_json, err_truncated = redact_and_truncate(
                        {"error": str(e) if trace_error_details else ""}, payload_max_bytes
                    )
                    span.add_event(
                        "iii.invocation.output",
                        attributes={
                            "iii.payload.json": err_json,
                            "iii.payload.truncated": err_truncated,
                            "iii.payload.ok": False,
                        },
                    )
                if trace_error_details:
                    span.record_exception(e)
                    span.set_status(trace.StatusCode.ERROR, str(e))
                else:
                    span.add_event("exception", {"exception.type": _error_type(e)})
                    span.set_status(trace.StatusCode.ERROR)
                response_traceparent = self._inject_traceparent()
                raise _TraceContextError(response_traceparent) from e
            if records:
                out_json, out_truncated = redact_and_truncate(outcome.result, payload_max_bytes)
                span.add_event(
                    "iii.invocation.output",
                    attributes={
                        "iii.payload.json": out_json,
                        "iii.payload.truncated": out_truncated,
                        "iii.payload.ok": True,
                    },
                )
            span.set_status(trace.StatusCode.OK)
            outcome.traceparent = self._inject_traceparent()

    async def _invoke_with_otel_context(
        self,
        function_id: str,
        handler: Callable[..., Awaitable[Any]],
        data: Any,
        traceparent: str | None,
        baggage: str | None,
        metadata: dict[str, Any] | None = None,
        trace_payloads: Callable[[Any], bool] | None = None,
        trace_error_details: bool = True,
    ) -> tuple[Any, str | None]:
        with self._execute_span(
            function_id, data, traceparent, baggage, trace_payloads, trace_error_details
        ) as outcome:
            try:
                outcome.result = await handler(data, metadata)
            except BaseException as error:
                # SystemExit / KeyboardInterrupt from a handler must not escape
                # the task and stop the SDK loop: it fails this invocation.
                guarded = guard_exit(error)
                if guarded is error:
                    raise
                raise guarded from error
        return outcome.result, outcome.traceparent

    def _materialize(
        self,
        data: Any,
        tracked: list[InputStream | OutputStream] | None = None,
        activation: dict[str, Any] | None = None,
    ) -> Any:
        """``data`` with its stream refs as :class:`InputStream` and
        :class:`OutputStream` (added to ``tracked``). Containers are rebuilt
        only along the path to a ref: without refs it is ``data`` itself (a
        private function's input passes by reference). In an engine-built
        ``Observed`` payload, the refs under ``input`` and ``output`` become
        :class:`StreamInfo`."""
        if _streams.is_observed_envelope(data, activation):
            return _streams.materialize_observed(data, self._stream_binding, tracked)
        return _streams.materialize(data, self._stream_binding, tracked)

    async def _create_pipe(
        self, buffer_size: int | None = None, *, require_socket: bool = False, deadline: float | None = None
    ) -> tuple[StreamChannelRef, StreamChannelRef]:
        """One pipe (``engine::channels::create``), owned by this worker: ``(writer ref, reader ref)``.
        Waits for the connection, unless ``require_socket``: the call is bound to the current one."""
        invocation_id = str(uuid.uuid4())
        creation = asyncio.ensure_future(self._invoke_remote(
            "engine::channels::create",
            {} if buffer_size is None else {"buffer_size": buffer_size},
            None,
            None,
            self._invocation_namespace(None, "engine::channels::create"),
            None,
            invocation_id=invocation_id,
            deadline=deadline,
            require_socket=require_socket,
        ))
        try:
            result = await asyncio.shield(creation)
        except asyncio.CancelledError:
            if any(frame.get("invocation_id") == invocation_id for frame in self._queue):
                creation.cancel()  # not sent yet: it does not go out
            creation.add_done_callback(self._release_late_pipe)
            raise
        return StreamChannelRef(**result["writer"]), StreamChannelRef(**result["reader"])

    def _release_late_pipe(self, creation: asyncio.Future[Any]) -> None:
        """The call ended before the engine answered with its pipe: the reader
        leaves, and the engine removes the channel."""
        if not creation.cancelled() and creation.exception() is None:
            _streams.release_refs(creation.result(), self._stream_binding)

    async def _plan_result(self, value: Any) -> _streams.Outbound:
        """A handler result about to be sent: the streams in it get pipes (pumped once it is sent).
        When a pipe cannot be made, nobody gets the result's streams back: they are ended."""
        plan = _streams.plan_outbound(value)
        try:
            await plan.create_pipes(self._create_pipe, self._stream_binding)
        except Exception as error:
            await plan.abandon(_streams._reason(error))
            raise
        return plan

    async def _send_answer(self, answer: InvocationResultMessage, plan: _streams.Outbound | None) -> None:
        """Sends a handler's answer, then starts the pumps of the streams in its result."""
        try:
            await self._send(answer)
        except BaseException as error:
            if plan is not None:
                await plan.cancel(_streams._reason(error))
            raise
        if plan is not None:
            plan.start()

    def _handle_invoke(
        self,
        invocation_id: str | None,
        path: str,
        data: Any,
        traceparent: str | None = None,
        baggage: str | None = None,
        metadata: dict[str, Any] | None = None,
        *,
        caller: dict[str, Any] | None = None,
        observe_depth: int = 0,
        activation: dict[str, Any] | None = None,
        fx_scope: _FxScope | None = None,
        publication_id: object = _MISSING,
        namespace: str | None = None,
    ) -> Coroutine[Any, Any, None]:
        # Resolve once, before yielding. Never dispatch a validated frame via a
        # second name lookup: that name might have been republished meanwhile.
        func = self._wire_entry(path)
        if publication_id is not _MISSING or fx_scope is not None or (func and func.needs_fx_function_policy):
            if not (
                isinstance(publication_id, str) and func is not None and func.handler is not None
                and self._publications.get(publication_id) is func and func.observe.publication_id == publication_id
                and self._registered_on_connection and self._is_open()
                and FEATURE_FX_PUBLICATION_V1 in self._engine_features
                and (namespace is None or namespace == self._socket_namespace)
                and func.observe.effective_id == path and func.observe.sent_epoch == self._connection_epoch
                and func.observe.released_epoch != self._connection_epoch
                and (fx_scope is None or (
                    FEATURE_FX_CONTEXT_V1 in self._engine_features and fx_scope.socket is self._ws
                    and isinstance(fx_scope.reference, str) and fx_scope.reference
                ))
            ):
                return self._deny_delivery(invocation_id, path)

        async def run() -> None:
            # A buffered withdrawal, rejection or reconnect may win the next
            # loop turn. Recheck the capture; never substitute another handler.
            if isinstance(publication_id, str) and (
                not self._is_open() or self._receipt_entry(path, self._socket_namespace, publication_id) is not func
            ):
                await self._deny_delivery(invocation_id, path)
                return
            token = set_context(ActiveInvocation(
                function_id=path, invocation_id=invocation_id or str(uuid.uuid4()), observe_depth=observe_depth,
                caller=caller, activation=activation, metadata=metadata, client=self,
            ))
            fx_token = _fx_scope.set(fx_scope)
            try:
                await self._handle_invoke_in_context(func, invocation_id, path, data, traceparent, baggage, metadata)
            finally:
                if fx_scope is not None:
                    fx_scope.active = False
                _fx_scope.reset(fx_token)
                reset_context(token)

        return run()

    async def _deny_delivery(self, invocation_id: str | None, path: str) -> None:
        message = "Delivery does not match a current function publication"
        if invocation_id:
            await self._send(InvocationResultMessage(
                invocation_id=invocation_id, function_id=path, error={"code": "FX_DENIED", "message": message},
            ))
        else:
            log.warning("FX_DENIED: %s", message)

    async def _handle_invoke_in_context(
        self,
        func: RemoteFunctionData | None,
        invocation_id: str | None,
        path: str,
        data: Any,
        traceparent: str | None,
        baggage: str | None,
        metadata: dict[str, Any] | None,
    ) -> None:
        if not func or not func.handler:
            error_code = "function_not_invokable" if func else "function_not_found"
            if func:
                error_msg = "Function is HTTP-invoked and cannot be invoked locally"
            else:
                error_msg = f"Function '{path}' not found"
            log.warning(error_msg)
            if invocation_id:
                await self._send(
                    InvocationResultMessage(
                        invocation_id=invocation_id,
                        function_id=path,
                        error={"code": error_code, "message": error_msg},
                    )
                )
            return

        # The streams the handler receives: what it leaves of them is settled when it returns (R2, R3).
        tracked: list[InputStream | OutputStream] = []
        try:
            ctx = current_context()
            resolved_data = self._materialize(data, tracked, ctx.activation if ctx is not None else None)
        except Exception as e:
            _log_failure(func.trace_error_details, e, "Failed to resolve stream refs")
            if invocation_id:
                await self._send(
                    InvocationResultMessage(
                        invocation_id=invocation_id,
                        function_id=path,
                        error=_handler_error_body(e),
                    )
                )
            return

        if not invocation_id:
            task = asyncio.create_task(
                self._invoke_unanswered(
                    path,
                    func.handler,
                    resolved_data,
                    traceparent,
                    baggage,
                    metadata,
                    tracked,
                    func.trace_payloads,
                    func.trace_error_details,
                )
            )
            task.add_done_callback(functools.partial(self._log_task_exception, details=func.trace_error_details))
            if _fx_scope.get() is not None:
                # The receiver already detached this delivery. Keep its scope alive
                # until the unanswered handler finishes; its callback logs failures.
                await asyncio.gather(task, return_exceptions=True)
            return

        # The engine evaluates the observers' capture and filters of every call it
        # routes (decision 55). On an observe.v2 engine the host runs the
        # function's match hook, and its answer names the observers the hook
        # matched, or its deliver hook, and its answer says it delivered the
        # call. The call is matched against the observers active when it starts.
        if self._delivers_v2():
            state = cast(FunctionObservers, func.observe)
            active = state.active
            hook = self._deliver_hooks.get(func.message.id)
            if hook is not None or active.match is not None or active.observers:
                await self._invoke_routed_and_deliver(
                    invocation_id,
                    path,
                    func,
                    state,
                    active,
                    hook,
                    data,
                    resolved_data,
                    traceparent,
                    baggage,
                    metadata,
                    tracked,
                )
                return

        try:
            result, response_traceparent = await self._invoke_with_otel_context(
                path,
                func.handler,
                resolved_data,
                traceparent,
                baggage,
                metadata,
                func.trace_payloads,
                func.trace_error_details,
            )
            try:
                plan = await self._plan_result(result)
            except Exception as error:
                # The streams of the result could not get their pipes: the call fails.
                _log_failure(func.trace_error_details, error, "Failed to send the streams of %s's result", path)
                _streams.guard(tracked, False, None, _streams._reason(error))
                await self._send(
                    InvocationResultMessage(
                        invocation_id=invocation_id,
                        function_id=path,
                        error=_handler_error_body(error),
                        traceparent=response_traceparent,
                    )
                )
                return
            _streams.guard(tracked, True, result, "", activated=_in_activation())
            await self._send_answer(
                InvocationResultMessage(
                    invocation_id=invocation_id,
                    function_id=path,
                    result=plan.value,
                    traceparent=response_traceparent,
                ),
                plan,
            )
        except _TraceContextError as te:
            original = te.__cause__
            if func.trace_error_details:
                log.exception(f"Error in handler {path}")
            else:
                log.error("Error in handler %s: %s", path, _error_type(cast(BaseException, original)))
            _streams.guard(tracked, False, None, _streams._reason(cast(BaseException, original)))
            await self._send(
                InvocationResultMessage(
                    invocation_id=invocation_id,
                    function_id=path,
                    error=_handler_error_body(cast(BaseException, original)),
                    traceparent=te.traceparent,
                )
            )
        except Exception as e:
            _log_failure(func.trace_error_details, e, "Error in handler %s", path)
            _streams.guard(tracked, False, None, _streams._reason(e))
            await self._send(
                InvocationResultMessage(
                    invocation_id=invocation_id,
                    function_id=path,
                    error=_handler_error_body(e),
                )
            )

    async def _invoke_unanswered(
        self,
        path: str,
        handler: Callable[..., Awaitable[Any]],
        data: Any,
        traceparent: str | None,
        baggage: str | None,
        metadata: dict[str, Any] | None,
        tracked: list[InputStream | OutputStream],
        trace_payloads: Callable[[Any], bool] | None = None,
        trace_error_details: bool = True,
    ) -> None:
        """An invocation nobody waits for (no ``invocation_id``): the handler, then the guard of its streams."""
        try:
            result, _ = await self._invoke_with_otel_context(
                path, handler, data, traceparent, baggage, metadata, trace_payloads, trace_error_details
            )
        except BaseException as error:
            _streams.guard(tracked, False, None, _streams._reason(original_error(error, (_TraceContextError,))))
            raise
        _streams.guard(tracked, True, result, "", activated=_in_activation())

    async def _invoke_routed_and_deliver(
        self,
        invocation_id: str,
        path: str,
        func: RemoteFunctionData,
        state: FunctionObservers,
        active: ActiveSet,
        hook: DeliverHook | None,
        data: Any,
        resolved_data: Any,
        traceparent: str | None,
        baggage: str | None,
        metadata: dict[str, Any] | None,
        tracked: list[InputStream | OutputStream],
    ) -> None:
        """A routed call of an observed function, or of one with a match or
        deliver hook, on an ``observe.v2`` engine: the handler, then its
        delivery, then the answer. The handler gets ``resolved_data`` (stream
        refs as streams); its delivery sees ``data``, the input as
        it arrived. The engine evaluates capture and filters (decision 55): the
        answer of a function with a deliver hook carries ``delivered: true``,
        that of a function with a match hook the ids it matched in
        ``matched``, and that of any other function neither."""
        handler = cast(Callable[..., Awaitable[Any]], func.handler)
        ctx = cast(ActiveInvocation, current_context())
        delivered = True if hook is not None else None
        started_at_ms = time.time() * 1000.0
        t0 = time.perf_counter()
        delivery: Delivery | None = None
        answer: InvocationResultMessage
        plan: _streams.Outbound | None = None
        try:
            with self._execute_span(
                path, resolved_data, traceparent, baggage, func.trace_payloads, func.trace_error_details
            ) as outcome:
                output: Any = None
                handler_error: BaseException | None = None
                try:
                    # Raw sources (async generators, files) as InputStreams: what the deliver hook sees.
                    output = _streams.wrap_sources(await handler(resolved_data, metadata), _streams.StreamScan())
                except asyncio.CancelledError:
                    raise
                except BaseException as error:
                    handler_error = error
                    _log_failure(func.trace_error_details, error, "Error in handler %s", path)
                delivery = Delivery(
                    state,
                    Call(
                        function_id=path,
                        invocation_id=invocation_id,
                        status="success" if handler_error is None else "error",
                        input=data,
                        output=output,
                        error=_handler_error_body(handler_error) if handler_error is not None else None,
                        caller=ctx.caller,
                        metadata=metadata,
                    ),
                    handler_error,
                    active,
                    routed=True,
                    started_at_ms=started_at_ms,
                    duration_ms=(time.perf_counter() - t0) * 1000.0,
                    observe_depth=ctx.observe_depth,
                )
                ok, value = await delivery.run_async(hook)
                if not ok:
                    raise guard_exit(value)
                outcome.result = value
            try:
                plan = await self._plan_result(value)
            except Exception as error:
                _log_failure(func.trace_error_details, error, "Failed to send the streams of %s's result", path)
                _streams.guard(tracked, False, None, _streams._reason(error))
                answer = InvocationResultMessage(
                    invocation_id=invocation_id,
                    function_id=path,
                    error=_handler_error_body(error),
                    traceparent=outcome.traceparent,
                    matched=_routed_matched(delivery, active, hook),
                    delivered=delivered,
                )
            else:
                _streams.guard(tracked, True, value, "", activated=ctx.activation is not None)
                answer = InvocationResultMessage(
                    invocation_id=invocation_id,
                    function_id=path,
                    result=plan.value,
                    traceparent=outcome.traceparent,
                    matched=_routed_matched(delivery, active, hook),
                    delivered=delivered,
                )
        except _TraceContextError as te:
            failure = original_error(cast(BaseException, te.__cause__))
            own = delivery is not None and failure is delivery.handler_error
            if not own:
                _log_failure(func.trace_error_details, failure, "Error in on_observation_deliver of %s", path)
            _streams.guard(tracked, False, None, _streams._reason(failure))
            answer = InvocationResultMessage(
                invocation_id=invocation_id,
                function_id=path,
                error=cast(Delivery, delivery).call.error if own else _answer_error_body(failure),
                traceparent=te.traceparent,
                matched=_routed_matched(delivery, active, hook),
                delivered=delivered,
            )
        await self._send_answer(answer, plan)

    # Connection state management

    def _set_connection_state(self, state: IIIConnectionState) -> None:
        if self._connection_state != state:
            self._connection_state = state
            if state == "connected":
                self._connected_event.set()
            else:
                self._connected_event.clear()
            for handler in list(self._connection_listeners):
                try:
                    handler(state)
                except Exception:
                    log.exception("Connection state listener raised")

    def add_connection_state_listener(
        self, handler: ConnectionStateCallback
    ) -> Callable[[], None]:
        """Subscribe to connection-state transitions.

        The handler is fired immediately with the current state (on the
        caller's thread), then once per transition. Transitions fire on the
        SDK's background event-loop thread: keep handlers fast and do not
        call sync SDK methods from them (they would raise ``RuntimeError``).
        Treat calls as state notifications, not edges. A state may rarely
        be observed twice around subscription. Registering the same handler
        twice fires it twice. Returns an idempotent unsubscribe function
        that removes only its own registration.

        Examples:
            >>> unsubscribe = worker.add_connection_state_listener(
            ...     lambda state: print(f"engine link: {state}")
            ... )
        """
        self._connection_listeners.append(handler)
        try:
            handler(self._connection_state)
        except Exception:
            log.exception("Connection state listener raised on initial fire")

        unsubscribed = False

        def unsubscribe() -> None:
            nonlocal unsubscribed
            if unsubscribed:
                return
            unsubscribed = True
            try:
                self._connection_listeners.remove(handler)
            except ValueError:
                pass

        return unsubscribe

    def get_address(self) -> str:
        """Return the engine address this worker resolved to.

        The explicit ``register_worker`` argument, else ``III_URL``, else
        :data:`DEFAULT_ENGINE_URL`. Mirrors the Rust SDK's ``address()`` and the
        Node SDK's ``getAddress()``.
        """
        return self._address

    def get_connection_state(self) -> IIIConnectionState:
        """Return the current WebSocket connection state.

        Returns:
            One of ``"disconnected"``, ``"connecting"``, ``"connected"``,
            ``"reconnecting"``, or ``"failed"``.

        Examples:
            >>> worker = register_worker("ws://localhost:49134")
            >>> if worker.get_connection_state() != "connected":
            ...     print("engine not reachable yet")
        """
        return self._connection_state

    @property
    def worker_id(self) -> str | None:
        """The worker ID assigned by the engine, or None if not yet registered."""
        return self._worker_id

    # Public API

    def register_function(
        self,
        function_id: str,
        handler_or_invocation: RemoteFunctionHandler | HttpInvocationConfig,
        *,
        description: str | None = None,
        metadata: dict[str, Any] | None = None,
        request_format: RegisterFunctionFormat | dict[str, Any] | None = None,
        response_format: RegisterFunctionFormat | dict[str, Any] | None = None,
        args_format: Any = None,
        private: bool = False,
        observable: bool = True,
        local_dispatch: bool = True,
        trace_payloads: bool | Callable[[Any], bool] = True,
        trace_error_details: bool = True,
    ) -> FunctionRef:
        """Register a function with the engine.

        Pass a handler for local execution, or an ``HttpInvocationConfig``
        for HTTP-invoked functions (Lambda, Cloudflare Workers, etc.).
        Passing an ``HttpInvocationConfig`` emits a :class:`FutureWarning`:
        HTTP-invoked functions are deprecated (iii-http-functions). Register a
        handler that makes the HTTP call instead.

        Handlers can be synchronous or asynchronous.  Sync handlers are
        automatically wrapped with ``run_in_executor`` so they do not
        block the event loop.  Each handler receives a ``data`` argument
        containing the call's payload, and may optionally accept a second
        ``metadata`` argument carrying per-invocation metadata (e.g.
        ``def handler(data, metadata=None)`` or ``def handler(data, *,
        metadata=None)``).  Metadata is only forwarded to handlers that
        declare a parameter literally named ``metadata``, so existing
        handlers, including ones with unrelated extra parameters,
        ``*args``, or ``**kwargs``, keep working unchanged.

        The handler's return value is what the function's observers observe.
        An event source's handler returns the event it is called with. What
        this worker does when the function is observed is set with the hook
        methods (``on_observer_added``, ``on_observer_removed``,
        ``on_observation_match``, ``on_observation_deliver``) on the client by id or
        on the returned ``FunctionRef``. Set ``on_observer_added`` and
        ``on_observer_removed`` by id before registering so they run for every
        observer: the engine may announce an observer before a hook set on the
        ``FunctionRef`` is in place.

        ``request_format`` and ``response_format`` are auto-extracted
        from the handler's type hints when omitted or passed as ``None``
        (the default).  To opt out of auto-extraction, pass an explicit
        schema (``RegisterFunctionFormat`` or ``dict``).  This behavior
        is Python-specific; the Node SDK relies on explicit schemas because
        TypeScript types are erased at runtime.  A schema that neither the
        option nor the type hints give is the ``request`` or ``response``
        of the function's entry in the worker's ``interface.json`` (iii fx),
        when the entry has one.

        Args:
            function_id: Unique string identifier for the function.
            handler_or_invocation: A callable handler or
                ``HttpInvocationConfig``.  Callable handlers receive
                ``data`` (the call's payload) as the first argument and
                may optionally accept ``metadata`` (per-invocation
                metadata) as a second argument; they may return a value.
            description: Human-readable description of what the function does.
            metadata: Arbitrary metadata attached to the function.
            request_format: Schema describing expected input.  When
                ``None`` (default), auto-extracted from the handler's
                first-parameter type hint, else ``request`` of the
                function's entry in ``interface.json``.  Pass an explicit
                schema to override; there is no way to register with no
                schema when the handler is typed.
            response_format: Schema describing the handler's return value,
                what observers observe.  Same auto-extraction semantics as
                ``request_format`` (the file's ``response``).
            args_format: JSON Schema (or a Pydantic model) of the observers'
                ``args``; the engine validates them (``INVALID_ARGS``). A
                function without it takes no args.
            private: Only this worker may call the function; others may
                observe it. This worker's own calls pass the input and the
                result by reference: the handler and hooks treat both as
                read-only.
            observable: ``False``: nobody may observe the function
                (``NOT_OBSERVABLE``), for functions whose payloads carry
                credentials.
            local_dispatch: Calls this worker makes to its own function run
                in-process once the engine confirmed it (default ``True``).
                Like a remote invocation, each local call to a sync handler
                runs on a thread of its own (one per call, not pooled), so the
                caller can stop waiting at its timeout. A sync handler that
                blocks for long should be async, or set ``False`` so its calls
                go through the engine (also for a handler that relies on
                engine-side effects).
            trace_payloads: ``False``: no call's input or output is recorded
                on the function's own ``execute`` span (the
                ``iii.invocation.input`` and ``iii.invocation.output``
                events), for a function whose payloads are a person's own
                data. Default ``True``, unless the process sets
                ``III_DISABLE_TRACE_PAYLOADS``, which turns them off for every
                function; ``True`` does not override it. A callable decides
                per call: it gets the input the handler gets, runs before the
                input is recorded and before the handler runs, and only while
                payloads are recorded at all (a recording span, without
                ``III_DISABLE_TRACE_PAYLOADS``); the output follows the same
                decision. Only ``True`` admits a call: a callable that raises
                (``SystemExit`` and ``KeyboardInterrupt`` included) or returns
                anything else records nothing (the call runs as usual). It
                must be synchronous: an ``async`` callable is refused. Admit
                what is known to be safe rather than exclude what is not, keep
                it cheap, with no I/O (it runs on the dispatch path of every
                recorded call), and leave its input unchanged: it is the
                object the handler gets. Only this function's span: an
                observer that captures the call, and a caller that passes the
                result on, record what they receive under their own settings.
                The span itself, its status and a failed call's ``exception``
                event are still recorded, and an error's message can quote the
                input (``trace_error_details=False`` keeps it out). It stays
                on this worker (the engine never sees it), and has no effect
                on an ``HttpInvocationConfig`` function, which runs no handler
                here.
            trace_error_details: ``False``: a failed call leaves no error text
                on the function's own ``execute`` span, for a function whose
                errors can quote a person's own data. That span still
                ends with an error status, but without a description, and its
                ``exception`` event carries the ``exception.type`` (the
                error's code when it carries one, as an ``InvocationError``
                does, else its class) without the message and the
                stacktrace. The error is also left out of the
                ``iii.invocation.output`` event of the failed call, and of
                what the SDK logs of the failure: the log names that same
                type. Default ``True``. The caller gets the whole error either
                way, and records it under its own settings, as does an
                observer that captures it. The input and output are
                ``trace_payloads``' to decide. It stays on this worker, and
                has no effect on an ``HttpInvocationConfig`` function.

        Functions with an explicit payload function reference in
        their request schema always route through the engine. They stay
        unregistered until the current connection advertises
        ``fx.function-policy.v1``.

        A function that declares ``args_format``, ``private`` or
        ``observable=False``, or has an ``on_observation_match`` or an
        ``on_observation_deliver``, needs an engine with ``observe.v2``: against
        an older engine it stays unregistered and ``UNSUPPORTED`` is logged
        once.

        Returns:
            A ``FunctionRef``: ``id``, the hook methods, ``observers()``,
            ``is_observed()`` and ``unregister()``.

        Raises:
            TypeError: If ``function_id`` is not a string, if
                ``handler_or_invocation`` is not callable or
                ``HttpInvocationConfig``, if ``args_format`` is not JSON, or
                if ``trace_payloads`` is neither a bool nor a synchronous
                callable, or if ``trace_error_details`` is not a bool.
            ValueError: If ``function_id`` is empty or already registered.

        Examples:
            >>> def greet(data):
            ...     return {'message': f"Hello, {data['name']}!"}
            >>> fn = worker.register_function("greet", greet, description="Greets a user")
            >>> fn.unregister()

            >>> from pydantic import BaseModel
            >>> class GreetInput(BaseModel):
            ...     name: str
            >>> class GreetOutput(BaseModel):
            ...     message: str
            >>> async def greet(data: GreetInput) -> GreetOutput:
            ...     req = GreetInput.model_validate(data)  # the handler gets a dict
            ...     return GreetOutput(message=f"Hello, {req.name}!")
            >>> fn = worker.register_function("greet", greet, description="Greets a user")

            >>> on_tick = worker.register_function(
            ...     "cron::on-tick", lambda tick: tick, args_format=CronArgs, private=True
            ... )

            >>> notes = worker.register_function("notes::read", read_note, trace_payloads=False)
            >>> query = worker.register_function(
            ...     "store::query", run_query, trace_payloads=lambda data: data.get("db") == "public"
            ... )
        """
        if not isinstance(function_id, str):
            raise TypeError(
                f"function_id must be str, got {type(function_id).__name__}"
            )
        if not function_id or not function_id.strip():
            raise ValueError("id is required")
        if function_id in self._functions:
            raise ValueError(f"function id '{function_id}' already registered")
        # Kept here, never sent.
        trace_payloads_rule = _trace_payloads_rule(trace_payloads)
        _check_trace_error_details(trace_error_details)

        resolved_args_format = (
            snapshot(_resolve_format(args_format), "args_format") if args_format is not None else None
        )
        handler_for_extraction = (
            handler_or_invocation if callable(handler_or_invocation) else None
        )
        if request_format is None and handler_for_extraction is not None:
            request_format = extract_request_format(handler_for_extraction)
        if response_format is None and handler_for_extraction is not None:
            response_format = extract_response_format(handler_for_extraction)
        # iii fx: the schemas of the function's entry in `interface.json`, when
        # the options and the handler's types give none.
        file_request, file_response = self._interface.schemas(function_id)
        if request_format is None:
            request_format = file_request
        if response_format is None:
            response_format = file_response
        func = RegisterFunctionInput(
            id=function_id,
            description=description,
            metadata=metadata,
            request_format=request_format,
            response_format=response_format,
        )
        # Only what the engine reads travels: the defaults (`private: false`,
        # `observable: true`) are left out, and hooks, `local_dispatch`,
        # `trace_payloads` and `trace_error_details` stay in this SDK.
        # iii fx: the function's entry of `interface.json`, the only source of
        # `effects`. A reconnect sends this same message again.
        effects, effects_warning = self._interface.effects(function_id)
        if effects_warning:
            log.warning(effects_warning)
        msg = RegisterFunctionMessage(
            id=func.id,
            invocation=handler_or_invocation if isinstance(handler_or_invocation, HttpInvocationConfig) else None,
            description=func.description,
            metadata=func.metadata,
            request_format=func.request_format,
            response_format=func.response_format,
            args_format=resolved_args_format,
            private=True if private else None,
            observable=None if observable else False,
            effects=effects,
        )
        # Isolate retained JSON fields from later caller mutations.
        msg = msg.model_copy(deep=True)
        # After the hello of an engine with fx.publication.v1 it goes out only
        # with a publication_id: it must fit with one.
        self._prepare_json(msg.model_copy(update={"publication_id": _PUBLICATION_ID_SIZE_PROBE}))
        needs_v2 = resolved_args_format is not None or private or not observable
        # Inspect JSON arrays and aliases as the engine receives them. A Python
        # tuple under a schema applicator has the same wire form as a list.
        needs_fx_function_policy = (
            msg.request_format is not None and has_function_ref(
                msg.model_dump(
                    mode="json", by_alias=True, exclude_none=True, include={"request_format"},
                )["request_format"]
            )
        )
        # In-process dispatch would skip the engine's input policy checks.
        local_dispatch = local_dispatch and not needs_fx_function_policy

        if isinstance(handler_or_invocation, HttpInvocationConfig):
            if needs_fx_function_policy:
                raise ValueError("Function policy is not supported for external HTTP invocations")
            warnings.warn(_HTTP_INVOCATION_DEPRECATION, FutureWarning, stacklevel=2)
            observe_state = FunctionObservers(
                function_id, local_dispatch, False, self._observe_host, private=private
            )
            data = RemoteFunctionData(
                message=msg, observe=observe_state, needs_v2=needs_v2,
                needs_fx_function_policy=needs_fx_function_policy,
            )
        else:
            if not callable(handler_or_invocation):
                actual_type = type(handler_or_invocation).__name__
                raise TypeError(
                    f"handler_or_invocation must be callable or HttpInvocationConfig, got {actual_type}"
                )
            handler = cast("Callable[..., Any]", handler_or_invocation)

            # Decide once, at registration time, whether this handler accepts
            # per-invocation metadata. 1-arg handlers keep working unchanged.
            metadata_mode = _metadata_passing_mode(handler)

            def _call_handler(input_data: Any, metadata: dict[str, Any] | None) -> Any:
                if metadata_mode == "positional":
                    return handler(input_data, metadata)
                if metadata_mode == "keyword":
                    return handler(input_data, metadata=metadata)
                return handler(input_data)

            is_async = is_async_callable(handler)
            if is_async:

                async def wrapped(input_data: Any, metadata: dict[str, Any] | None = None) -> Any:
                    return await _call_handler(input_data, metadata)

            else:

                async def wrapped(input_data: Any, metadata: dict[str, Any] | None = None) -> Any:
                    # A thread of its own, started in a copy of this context:
                    # the current invocation and the OpenTelemetry context
                    # (the `execute` span) follow the handler.
                    return await run_in_thread(_call_handler, input_data, metadata)

            observe_state = FunctionObservers(function_id, local_dispatch, True, self._observe_host, private=private)
            data = RemoteFunctionData(
                message=msg,
                handler=wrapped,
                observe=observe_state,
                call_sync=None if is_async else _call_handler,
                needs_v2=needs_v2,
                needs_fx_function_policy=needs_fx_function_policy,
                trace_payloads=trace_payloads_rule,
                trace_error_details=trace_error_details,
            )
        # Stored before it is sent: the engine's `functionregistered` must find it.
        self._functions[func.id] = data
        self._schedule_registration(func.id, data)

        if (
            self._has_observer_hooks(function_id)
            and self._registered_on_connection
            and FEATURE_OBSERVE_V1 not in self._engine_features
        ):
            self._warn_hooks_inactive(function_id)

        func_id = func.id

        def unregister() -> None:
            if self._functions.get(func_id) is data:
                del self._functions[func_id]
            self._schedule_withdrawal(func_id, data)
            observe_state.dispose()

        return FunctionRef(self, func_id, unregister)

    # observer hooks

    @overload
    def on_observer_added(self, function_id_or_hook: AddedT) -> AddedT: ...
    @overload
    def on_observer_added(self, function_id_or_hook: None) -> None: ...
    @overload
    def on_observer_added(self, function_id_or_hook: str) -> Callable[[AddedT], AddedT]: ...
    @overload
    def on_observer_added(self, function_id_or_hook: str, hook: AddedT) -> AddedT: ...
    @overload
    def on_observer_added(self, function_id_or_hook: str, hook: None) -> None: ...
    def on_observer_added(self, function_id_or_hook: Any, hook: Any = _MISSING) -> Any:
        """Sets what runs when an observer is added, before it is accepted:
        for every function this worker hosts (``on_observer_added(hook)``), or
        for one (``on_observer_added("fn::id", hook)``). Works as a decorator,
        ``@iii.on_observer_added`` or ``@iii.on_observer_added("fn::id")``, and
        returns the hook; ``None`` removes it.

        The worker's hook runs, then the function's; the observer is accepted
        (acked, then active) once both resolved. A hook that raises rejects
        the observer with the :class:`ObserveRejection` it raised, or
        ``OBSERVE_REJECTED``; one still running after 30 s rejects it with
        ``OWNER_TIMEOUT``. Then the ``on_observer_removed`` of each level whose
        hook already resolved runs. Hooks may be sync (on a thread of their
        own) or async, and the hooks of one function run one at a time.

        Hooks are stored by function id, so they can be set before the
        function is registered (which makes them run for every observer) and
        stay in place across ``unregister()``. A hook set while the function
        already has active observers runs for each of them at once (a raise
        rejects that observer) and logs one warning. A second after the
        connection is registered, and after the last hook set by id, a
        warning names each hook id this worker has not registered.

        Examples:
            >>> @iii.on_observer_added            # every function this worker hosts
            ... async def retain(obs):
            ...     await events.retain()
            >>> @iii.on_observer_added("cron::on-tick")
            ... def start(obs):
            ...     scheduler.retain(obs.args["expression"])
        """
        if isinstance(function_id_or_hook, str):
            function_id = function_id_or_hook
            if hook is _MISSING:

                def decorator(fn: AddedT) -> AddedT:
                    self._set_added_hook(function_id, fn)
                    return fn

                return decorator
            self._set_added_hook(function_id, hook)
            return hook
        if hook is not _MISSING:
            raise TypeError("on_observer_added takes a hook, or a function id and a hook")
        self._set_added_hook(None, function_id_or_hook)
        return function_id_or_hook

    @overload
    def on_observer_removed(self, function_id_or_hook: RemovedT) -> RemovedT: ...
    @overload
    def on_observer_removed(self, function_id_or_hook: None) -> None: ...
    @overload
    def on_observer_removed(self, function_id_or_hook: str) -> Callable[[RemovedT], RemovedT]: ...
    @overload
    def on_observer_removed(self, function_id_or_hook: str, hook: RemovedT) -> RemovedT: ...
    @overload
    def on_observer_removed(self, function_id_or_hook: str, hook: None) -> None: ...
    def on_observer_removed(self, function_id_or_hook: Any, hook: Any = _MISSING) -> Any:
        """Sets what runs when an accepted observer goes (on ``unobserve``, on
        disposal, after a late rejection): for every function this worker
        hosts, or for one. The same forms as :meth:`on_observer_added`.

        It runs exactly once for every accepted observer, the function's hook
        and then the worker's, and never for an observer that was not
        accepted. An error it raises is logged; the observer is removed
        either way.

        Examples:
            >>> iii.on_observer_removed(lambda obs: events.release())
            >>> @iii.on_observer_removed("cron::on-tick")
            ... def stop(obs):
            ...     scheduler.release(obs.args["expression"])
        """
        if isinstance(function_id_or_hook, str):
            function_id = function_id_or_hook
            if hook is _MISSING:

                def decorator(fn: RemovedT) -> RemovedT:
                    self._set_removed_hook(function_id, fn)
                    return fn

                return decorator
            self._set_removed_hook(function_id, hook)
            return hook
        if hook is not _MISSING:
            raise TypeError("on_observer_removed takes a hook, or a function id and a hook")
        self._set_removed_hook(None, function_id_or_hook)
        return function_id_or_hook

    @overload
    def on_observation_match(self, function_id: str) -> Callable[[MatchT], MatchT]: ...
    @overload
    def on_observation_match(self, function_id: str, hook: MatchT) -> MatchT: ...
    @overload
    def on_observation_match(self, function_id: str, hook: MatchKeys) -> MatchKeys: ...
    @overload
    def on_observation_match(self, function_id: str, hook: None) -> None: ...
    @overload
    def on_observation_match(
        self, function_id: str, *, observer: Callable[[Observer], Key], call: Callable[[Call[Any, Any]], Key]
    ) -> MatchKeys: ...
    def on_observation_match(
        self, function_id: str, hook: Any = _MISSING, *, observer: Any = None, call: Any = None
    ) -> Any:
        """Sets which observers want each call of one function. By default
        every observer wants every call; iii's delivery then applies their
        capture and filters, and an ``on_observation_deliver`` receives only the
        observers that matched.

        As a predicate, ``hook(obs, call) -> bool`` is asked once per
        observation: for every call, once for each active observer, before
        its filters; a predicate that raises counts as no match for that
        observer. As keys, ``observer=`` and ``call=`` key functions each
        return a string or strings, and an observer wants a call when they
        share a key: the SDK computes an observer's keys once, when it is
        accepted, and files it under each, so a call costs one lookup per key
        whatever the number of observers. An observer whose key function
        raises is rejected (``OBSERVE_REJECTED``); a call whose key function
        raises matches no observer. A match hook that raises is logged once
        per function. Wildcards are keys too: file an observer of every table
        under ``"primary|*|insert"`` and give a change the keys
        ``"primary|orders|insert"``, ``"primary|orders|*"``,
        ``"primary|*|insert"`` and ``"primary|*|*"``.

        Works as a decorator for a predicate
        (``@iii.on_observation_match("fn::id")``) and returns the hook (a
        :class:`MatchKeys` for the keys form); ``None`` removes it, and every
        observer gets every call again. A match
        hook set while the function has active observers is applied to them
        on the SDK loop, which rebuilds the index from them. Predicates and
        key functions are sync: they run on every call. A function with a
        match hook needs an engine with ``observe.v2``: against an older one
        it stays unregistered, and ``UNSUPPORTED`` is logged once.

        Examples:
            >>> iii.on_observation_match(
            ...     "cron::on-tick", lambda obs, call: obs.args["expression"] == call.input["expression"]
            ... )
            >>> iii.on_observation_match(
            ...     "database::on-row-changed",
            ...     observer=lambda obs: f"{obs.args['table']}|{obs.args['op']}",
            ...     call=lambda call: f"{call.input['table']}|{call.input['op']}",
            ... )
        """
        if not isinstance(function_id, str):
            raise TypeError("on_observation_match takes a function id, and a predicate or observer= and call=")
        if observer is not None or call is not None:
            if hook is not _MISSING:
                raise TypeError("on_observation_match takes a predicate or observer= and call= key functions, not both")
            if observer is None or call is None:
                raise TypeError("on_observation_match: keys take both observer= and call=")
            keys = MatchKeys(observer=observer, call=call)
            self._set_match_hook(function_id, keys)
            return keys
        if hook is _MISSING:

            def decorator(fn: MatchT) -> MatchT:
                self._set_match_hook(function_id, fn)
                return fn

            return decorator
        self._set_match_hook(function_id, hook)
        return hook

    @overload
    def on_observation_deliver(self, function_id: str) -> Callable[[DeliverT], DeliverT]: ...
    @overload
    def on_observation_deliver(self, function_id: str, hook: DeliverT) -> DeliverT: ...
    @overload
    def on_observation_deliver(self, function_id: str, hook: None) -> None: ...
    def on_observation_deliver(self, function_id: str, hook: Any = _MISSING) -> Any:
        """Delivers each call of one function itself: ``hook(call,
        observers)`` receives the :class:`Call` and the observers that matched
        it (``on_observation_match``, or all of them), as a snapshot taken when
        the call started, and what it returns (or raises) is what the caller
        gets back. iii delivers nothing for that function: the hook calls
        through observers (``iii.call({"observer": obs, ...})``) and applies
        their capture and filters with ``obs.matches(call)``. Works as a
        decorator (``@iii.on_observation_deliver("fn::id")``) and returns the
        hook; ``None`` restores iii's delivery.

        The hook runs inside the function's invocation, so the calls it makes
        have that invocation as their caller. A sync hook runs on a thread of
        its own. A function with a deliver hook needs an engine with
        ``observe.v2``.

        Examples:
            >>> @iii.on_observation_deliver("http::on-request")
            ... async def route(call, observers):
            ...     obs = routes.match(call.input)
            ...     if obs is None:
            ...         return {"status_code": 404}
            ...     if not obs.matches(call):
            ...         return {"status_code": 422}
            ...     return await iii.call_async({"observer": obs, "payload": call.input})
        """
        if not isinstance(function_id, str):
            raise TypeError("on_observation_deliver takes a function id, and a hook")
        if hook is _MISSING:

            def decorator(fn: DeliverT) -> DeliverT:
                self._set_deliver_hook(function_id, fn)
                return fn

            return decorator
        self._set_deliver_hook(function_id, hook)
        return hook

    def _set_added_hook(self, function_id: str | None, hook: AddedHook | None) -> None:
        if hook is not None and not callable(hook):
            raise TypeError(f"on_observer_added: the hook must be callable, got {type(hook).__name__}")
        if function_id is None:
            self._worker_added = hook
            targets = [cast(FunctionObservers, fn.observe) for fn in list(self._functions.values())]
        else:
            if hook is None:
                self._added_hooks.pop(function_id, None)
            else:
                self._added_hooks[function_id] = hook
                self._hook_set_by_id()
            state = self._observe_state(function_id)
            targets = [state] if state is not None else []
        if hook is not None:
            level: Level = "worker" if function_id is None else "function"
            for state in targets:
                state.catch_up(level)

    def _set_removed_hook(self, function_id: str | None, hook: RemovedHook | None) -> None:
        if hook is not None and not callable(hook):
            raise TypeError(f"on_observer_removed: the hook must be callable, got {type(hook).__name__}")
        if function_id is None:
            self._worker_removed = hook
        elif hook is None:
            self._removed_hooks.pop(function_id, None)
        else:
            self._removed_hooks[function_id] = hook
            self._hook_set_by_id()

    def _set_match_hook(self, function_id: str, hook: MatchHook | None) -> None:
        if hook is None:
            self._match_hooks.pop(function_id, None)
        else:
            if isinstance(hook, MatchKeys):
                functions: tuple[Any, ...] = (hook.observer, hook.call)
            elif callable(hook):
                functions = (hook,)
            else:
                raise TypeError(
                    f"on_observation_match: the hook must be a predicate, MatchKeys or None, got {type(hook).__name__}"
                )
            for fn in functions:
                if not callable(fn):
                    raise TypeError(f"on_observation_match: a key function must be callable, got {type(fn).__name__}")
                if is_async_callable(fn):
                    raise TypeError(
                        "on_observation_match: predicates and key functions are sync; they run on every call"
                    )
            self._match_hooks[function_id] = hook
            self._hook_set_by_id()
        state = self._observe_state(function_id)
        if state is not None:
            state.match_changed()
            # It decides whether the function needs observe.v2.
            self._schedule_registration(function_id)

    def _set_deliver_hook(self, function_id: str, hook: DeliverHook | None) -> None:
        if hook is not None and not callable(hook):
            raise TypeError(f"on_observation_deliver: the hook must be callable, got {type(hook).__name__}")
        if hook is None:
            self._deliver_hooks.pop(function_id, None)
        else:
            self._deliver_hooks[function_id] = hook
            self._hook_set_by_id()
        if self._observe_state(function_id) is not None:
            # It decides whether the function needs observe.v2.
            self._schedule_registration(function_id)

    def observers(self, function_id: str) -> list[Observer]:
        """The active observers of a function this worker hosts, as it sees them.

        Examples:
            >>> for obs in iii.observers("cron::on-tick"):
            ...     print(obs.id, obs.args)
        """
        state = self._observe_state(function_id)
        return state.observers() if state is not None else []

    def is_observed(self, function_id: str, call: CallLike | None = None) -> bool:
        """Whether a call of a function this worker hosts would reach anyone,
        so a source can skip building an event nobody wants.

        Without ``call``: whether the function has any active observer (one
        load). With ``call`` (a :class:`Call` or a partial one,
        ``{"input": ...}``) on a function matched by keys
        (``on_observation_match``): whether an observer is filed under one of
        the call's keys. On any other function the call is ignored.

        Examples:
            >>> if iii.is_observed("database::on-row-changed", {"input": change}):
            ...     iii.call({"function_id": "database::on-row-changed", "payload": change})
        """
        state = self._observe_state(function_id)
        return state.is_observed(call) if state is not None else False

    # calling

    def call(self, request: "dict[str, Any] | CallRequest") -> Any:
        """Call a function and return its result.

        <!-- docs:expand-params -->

        The routing behavior and return type depend on the ``action`` field:

        - No action: synchronous, waits for the function to return.
        - ``CallAction.Enqueue(...)``: async via named queue, returns a dict
          with ``messageReceiptId``.
        - ``CallAction.Void()``: fire-and-forget, returns ``None``.

        A function this worker registered with a handler, once the engine
        confirmed it, runs in-process (local dispatch): a sync handler on a
        thread of its own (the caller waits up to the timeout), an async one
        on the SDK loop. Its observers are still delivered to, and only
        matched calls reach the engine. ``dispatch="remote"`` (or
        ``action=Enqueue``) always goes through the engine. Whatever a local
        handler raises, ``BaseException``s such as ``KeyboardInterrupt`` and
        ``SystemExit`` included, reaches the caller as an
        :class:`InvocationError` with the original as its ``__cause__``: an
        ``InvocationError`` the handler raised with a string code and message
        keeps its code, anything else is ``invocation_failed`` (for a ``Void``
        call nothing reaches the caller: the error is logged).

        ``metadata`` is any JSON value; the handler receives it beside the
        payload, and ``None`` is no metadata.

        A request with ``observer`` (an :class:`Observer` of a function this
        worker hosts) calls through it: the engine runs the observer's target
        with its policy (``max_fires``, expiry, ``max_in_flight``), metadata
        sidecar and loop guard, and the call resolves to the target's result.
        It takes no ``metadata``: the target's metadata argument is the
        observer's registration metadata, and a request that names metadata
        raises ``ValueError`` before anything is sent.
        The payload goes as given: filters are applied where the worker
        chooses observers: iii's delivery, or ``obs.matches(call)`` in an
        ``on_observation_deliver``. A host also calls through an observer to
        send it something of its own, such as its initial state once it is
        accepted (see :meth:`Observer.accepted`).

        Args:
            request: A ``CallRequest`` or dict with ``function_id`` (or
                ``observer``), ``payload``, and optional ``action`` /
                ``timeout_ms`` / ``metadata`` / ``namespace`` / ``dispatch``
                (``"auto"``, the default, or ``"remote"``).

        Returns:
            The function's return value for synchronous (no-action) calls,
            a ``{"messageReceiptId": ...}`` dict for enqueue actions, or
            ``None`` for void actions.

        Raises:
            InvocationError: For any engine rejection. Inspect ``code``:
                ``'TIMEOUT'`` if the invocation timed out, ``'FORBIDDEN'`` if
                RBAC denied it or the function is private to another worker;
                for a call through an observer ``'NOT_FUNCTION_OWNER'``,
                ``'OBSERVER_NOT_FOUND'``, ``'OBSERVER_NOT_ACTIVE'``,
                ``'OVERFLOW'``, ``'LOOP_GUARD'``.
            RuntimeError: Called from a thread whose event loop is running, with a
                stream that runs on that loop (``InputStream.from_iter()`` of an
                async iterable, ``OutputStream.to()`` of an asyncio writer): use
                ``call_async``.

        Examples:
            >>> result = worker.call({'function_id': 'greet', 'payload': {'name': 'World'}})
            >>> worker.call({'function_id': 'notify', 'payload': {}, 'action': CallAction.Void()})
            >>> worker.call({'observer': obs, 'payload': request})  # in a deliver hook
        """
        req = self._prepare_call(request, sync=True)
        if req.streams:
            self._check_not_blocking_a_stream(req)
        if req.local is not None:
            return self._invoke_local_sync(req)
        return self._run_on_loop(self._invoke_remote_call(req))

    @staticmethod
    def _check_not_blocking_a_stream(call: _Request) -> None:
        """``call()`` blocks its thread: a stream of the payload that runs on this
        thread's event loop would wait for it forever. Raised before anything is sent."""
        loop = _streams._running_loop()
        if loop is None:
            return
        bound = _streams.bound_to(call.payload, loop)
        if bound:
            raise RuntimeError(
                f"iii.call() would block the event loop that {bound[0]!r} runs on (an InputStream.from_iter() "
                "of an async iterable, or an OutputStream.to() of a writer that is not a file object, made on "
                "this loop): the stream could never be read or written. Use `await iii.call_async(...)` here."
            )

    async def call_async(self, request: "dict[str, Any] | CallRequest") -> Any:
        """Call a function and return its result (on any event loop).

        The routing behavior and return type depend on the ``action`` field:

        - No action: synchronous, waits for the function to return.
        - ``CallAction.Enqueue(...)``: async via named queue, returns a dict
          with ``messageReceiptId``.
        - ``CallAction.Void()``: fire-and-forget, returns ``None``.

        A function this worker registered with a handler, once the engine
        confirmed it, runs in-process on the calling loop (a sync handler on
        a thread of its own); ``dispatch="remote"`` (or ``action=Enqueue``)
        always goes through the engine. A request with ``observer`` calls
        through it, as for :meth:`call`.

        Args:
            request: A ``CallRequest`` or dict with ``function_id`` (or
                ``observer``), ``payload``, and optional ``action`` /
                ``timeout_ms`` / ``metadata`` / ``namespace`` / ``dispatch``
                (``"auto"`` or ``"remote"``).

        Returns:
            The function's return value for synchronous (no-action) calls,
            a ``{"messageReceiptId": ...}`` dict for enqueue actions, or
            ``None`` for void actions.

        Raises:
            InvocationError: For any engine rejection. Inspect ``code``:
                ``'TIMEOUT'`` if the invocation timed out, ``'FORBIDDEN'`` if
                RBAC denied it.

        Examples:
            >>> result = await worker.call_async({'function_id': 'greet', 'payload': {'name': 'World'}})
            >>> await worker.call_async(
            ...     {'observer': obs, 'payload': state, 'action': CallAction.Void()}
            ... )
        """
        req = self._prepare_call(request)
        if req.local is not None:
            return await self._invoke_local_async(req)
        return await self._on_sdk_loop(self._invoke_remote_call(req))

    def trigger(self, request: "dict[str, Any] | CallRequest") -> Any:
        """Call a function: :meth:`call` under its 0.25 name.

        .. deprecated:: 0.26.0
            Use :meth:`call`.
        """
        return self.call(request)

    async def trigger_async(self, request: "dict[str, Any] | CallRequest") -> Any:
        """Call a function: :meth:`call_async` under its 0.25 name.

        .. deprecated:: 0.26.0
            Use :meth:`call_async`.
        """
        return await self.call_async(request)

    def register_trigger(self, *_args: Any, **_kwargs: Any) -> NoReturn:
        """Removed in 0.26.0: raises an error that points to :meth:`observe`."""
        raise RuntimeError(
            "register_trigger was removed in iii 0.26.0: bind functions with iii.observe(source, target). "
            'register_trigger({"type": "cron", "function_id": fn, "config": config}) becomes '
            'iii.observe({"function_id": "cron::on-tick", "args": config}, fn). '
            f"Every trigger type's function is in the migration guide: {_UPGRADE_GUIDE}"
        )

    def register_trigger_type(self, *_args: Any, **_kwargs: Any) -> NoReturn:
        """Removed in 0.26.0: raises an error that points to :meth:`register_function` and the observer hooks."""
        raise RuntimeError(
            "register_trigger_type was removed in iii 0.26.0: a trigger type is now a function that consumers observe. "
            'Register it with register_function("<worker>::on-<event>", lambda event: event, '
            "args_format=..., private=True), move the TriggerHandler to on_observer_added and on_observer_removed, "
            f"and call the function once per event. Migration guide: {_UPGRADE_GUIDE}{_TRIGGER_TYPE_SECTION}"
        )

    def unregister_trigger_type(self, *_args: Any, **_kwargs: Any) -> NoReturn:
        """Removed in 0.26.0: raises an error that points to ``FunctionRef.unregister``."""
        raise RuntimeError(
            "unregister_trigger_type was removed in iii 0.26.0: a trigger type is now a function. "
            "Unregister it with the FunctionRef that register_function returns: function_ref.unregister(). "
            f"Migration guide: {_UPGRADE_GUIDE}{_TRIGGER_TYPE_SECTION}"
        )

    def _fx_reference(self) -> str | None:
        scope = _fx_scope.get()
        if scope is None:
            return None
        if (not scope.active or scope.client is not self or scope.socket is not self._ws
                or not self._registered_on_connection or FEATURE_FX_CONTEXT_V1 not in self._engine_features
                or not self._is_open() or not isinstance(scope.reference, str) or not scope.reference):
            raise InvocationError(code="FX_CONTEXT_UNAVAILABLE", message="Restricted invocation context is unavailable")
        return scope.reference

    def _owned_policy(self, function_id: str, namespace: str | None) -> RemoteFunctionData | None:
        if not self._functions:
            return None
        data = self._wire_entry(function_id)
        if data is None or not data.needs_fx_function_policy:
            return None
        if namespace is not None and namespace != self._destination_worker_namespace():
            return None
        return data

    def _prepare_call(self, request: "dict[str, Any] | CallRequest", sync: bool = False) -> _Request:
        """Normalizes a call request and picks the path (local or routed). ``sync``:
        the caller blocks its thread (``call()``) while the call runs."""
        fx_reference = self._fx_reference()
        if self._fatal_error is not None:
            raise self._fatal_error
        # Read field by field: `observer` is an Observer, not something to dump.
        req: dict[str, Any] = (
            request
            if isinstance(request, dict)
            else {name: getattr(request, name) for name in CallRequest.model_fields}
        )
        action = req.get("action")
        if isinstance(action, dict):
            if action.get("type") == "enqueue":
                action = CallActionEnqueue(queue=action["queue"])
            elif action.get("type") == "void":
                action = CallActionVoid()
        dispatch = req.get("dispatch")
        if dispatch not in (None, "auto", "remote"):
            raise ValueError(f"dispatch must be 'auto' or 'remote', got {dispatch!r}")
        timeout_ms = req.get("timeout_ms") or self._options.invocation_timeout_ms
        # Raw sources (async generators, open binary files) become InputStreams here, on the
        # caller's loop: an async generator is read where it was made.
        scan = _streams.StreamScan()
        payload = _streams.wrap_sources(req.get("payload"), scan, here=not sync)
        if isinstance(action, CallActionEnqueue) and (scan.streams or scan.refs):
            raise InvocationError(
                code="STREAM_NOT_ALLOWED",
                message=_STREAM_NOT_ALLOWED,
                function_id=req.get("function_id") if isinstance(req.get("function_id"), str) else None,
            )
        observer = req.get("observer")
        if observer is not None:
            # Through an observer: always the engine, which routes to the
            # observer's stored target (no namespace) with its policy and metadata.
            if not isinstance(observer, Observer):
                raise TypeError(f"call: observer must be an iii.Observer, got {type(observer).__name__}")
            for name in ("function_id", "namespace"):
                if req.get(name) is not None:
                    raise ValueError(f"call: a call through an observer takes no {name}")
            # Its target's metadata is the observer's: refused before anything
            # is sent (decision 53). ``None`` is no metadata.
            if req.get("metadata") is not None:
                raise ValueError(_OBSERVER_CALL_METADATA)
            if isinstance(action, CallActionEnqueue):
                raise ValueError("call: a call through an observer cannot be enqueued")
            return _Request(
                function_id=observer.target,
                payload=payload,
                action=action,
                metadata=None,
                namespace=None,
                timeout_ms=timeout_ms,
                observer_id=observer.id,
                streams=scan.streams,
            )
        function_id = req.get("function_id")
        if not isinstance(function_id, str) or not function_id:
            raise ValueError("call: function_id (or observer) is required")
        # Engine-owned builtins stay in ``default``. Other implicit calls stay
        # in this worker's namespace. An explicit request namespace wins.
        namespace = self._invocation_namespace(req.get("namespace"), function_id, "CallRequest.namespace")
        call = _Request(
            function_id=function_id,
            payload=payload,
            action=action,
            metadata=req.get("metadata"),
            namespace=namespace,
            timeout_ms=timeout_ms,
            policy=self._owned_policy(function_id, namespace),
            streams=scan.streams,
        )
        # Local dispatch: a function this worker hosts, confirmed by the engine
        # for in-process calls, in the namespace it registered in. `enqueue`
        # expects a queue receipt and an inherited FX scope needs the engine's policy check.
        if (
            call.policy is None and fx_reference is None and dispatch != "remote"
            and not isinstance(action, CallActionEnqueue)
        ):
            fn = self._functions.get(function_id)
            state = fn.observe if fn is not None else None
            if (
                fn is not None
                and fn.handler is not None
                and isinstance(state, FunctionObservers)
                and state.local_dispatch
                and (namespace is None or namespace == state.namespace)
            ):
                parent = current_context()
                # Re-entrancy guard: a deeper chain of local calls goes through
                # the engine, so recursive self-calls cannot overflow the stack.
                if parent is None or parent.local_depth < _MAX_LOCAL_DEPTH:
                    call.local = fn
                    call.state = state
        return call

    async def _invoke_remote_call(self, call: _Request) -> Any:
        """A call through the engine (SDK loop). Each stream value in the payload gets
        a pipe (or travels on as its ref); the pumps start once the call is sent. The
        call resolves after the sinks it carried finished (R4), and the refs in its
        result arrive as streams."""
        activation = {"observer_id": call.observer_id} if call.observer_id is not None else None
        # The call's timeout also bounds the wait for its sinks (R4), from the start of the call.
        deadline = self._loop.time() + call.timeout_ms / 1000.0
        invocation_id = str(uuid.uuid4())
        plan: _streams.Outbound | None = None
        payload = call.payload
        sent = False

        def start_streams() -> None:
            nonlocal sent
            sent = True
            assert plan is not None
            plan.start()

        restricted = call.policy is not None or self._fx_reference() is not None
        if call.streams:
            if call.policy is not None:
                try:
                    await asyncio.wait_for(
                        self._policy_invocation_socket(call.function_id, call.policy, call.namespace),
                        max(0.0, deadline - self._loop.time()),
                    )
                except asyncio.TimeoutError:
                    raise InvocationError(
                        code="TIMEOUT", message=f"invocation timed out after {call.timeout_ms}ms",
                        function_id=call.function_id, invocation_id=invocation_id,
                    ) from None
            # A pipe that cannot be made fails the call before it is sent. The
            # call's timeout bounds the pipes; theirs is longer, for a late reply.
            plan = _streams.plan_outbound(payload)
            late = deadline + self._options.invocation_timeout_ms / 1000.0
            create_pipe = partial(self._create_pipe, require_socket=restricted, deadline=late)
            pipes = plan.create_pipes(create_pipe, self._stream_binding)
            try:
                await asyncio.wait_for(pipes, max(0.0, deadline - self._loop.time()))
            except asyncio.TimeoutError:
                plan.restore()  # The pipe coroutine may not have started.
                raise InvocationError(
                    code="TIMEOUT", message=f"invocation timed out after {call.timeout_ms}ms",
                    function_id=call.function_id, invocation_id=invocation_id,
                ) from None
            payload = plan.value
        try:
            if (
                call.streams and activation is None
                and self._owned_policy(call.function_id, call.namespace) is not call.policy
            ):
                raise self._changed_policy_registration(call.function_id)
            result = await self._invoke_remote(
                call.function_id,
                payload,
                call.action,
                call.metadata,
                call.namespace,
                call.timeout_ms,
                activation=activation,
                on_sent=start_streams if plan is not None else None,
                invocation_id=invocation_id,
                policy=call.policy,
                deadline=deadline,
            )
        except BaseException as error:
            if plan is not None:
                await plan.cancel(_streams._reason(error), release_forwarded=restricted and not sent)
                failed = plan.sink_failure()
                if failed is not None and not isinstance(error, asyncio.CancelledError):
                    # The caller's own sink failed: the function's writes failed after it.
                    raise StreamAbortedError(failed.reason, function_id=call.function_id) from _streams.cause_of(failed)
            raise
        if plan is not None and plan.has_sinks and not isinstance(call.action, CallActionVoid):
            try:
                finished = await plan.wait_sinks(result, max(0.0, deadline - self._loop.time()))
                if not finished:
                    timeout = InvocationError(
                        code="TIMEOUT",
                        message=f"invocation timed out after {call.timeout_ms}ms",
                        function_id=call.function_id,
                        invocation_id=invocation_id,
                    )
                    await plan.abort_sinks(timeout.message)
                    raise timeout
            except BaseException as error:
                # The caller does not get the result: the streams it hands over to read are released.
                _streams.release_refs(result, self._stream_binding)
                if isinstance(error, asyncio.CancelledError):
                    _streams._spawn(plan.cancel("the call was cancelled"))
                elif isinstance(error, StreamAbortedError):
                    raise StreamAbortedError(
                        error.reason, close_code=error.close_code, function_id=call.function_id
                    ) from _streams.cause_of(error)
                raise
        if call.action is not None:
            return result
        return self._materialize(result)

    @staticmethod
    def _changed_policy_registration(function_id: str) -> InvocationError:
        return InvocationError(
            code="function_not_found", message="The owned policy-bearing registration changed", function_id=function_id,
        )

    def _policy_registration_ready(
        self, function_id: str, data: RemoteFunctionData, namespace: str | None
    ) -> bool:
        if self._functions.get(data.message.id) is not data:
            raise self._changed_policy_registration(function_id)
        if self._fatal_error is not None:
            raise self._fatal_error
        if not self._running or self._connection_state == "failed":
            raise InvocationError(code="NOT_CONNECTED", message="Worker is not connected", function_id=function_id)
        if not self._is_open() or not self._registered_on_connection:
            return False
        if namespace is not None and namespace != self._socket_namespace:
            raise self._changed_policy_registration(function_id)
        missing = self._missing_policy_feature(function_id, data)
        if missing is not None:
            raise InvocationError(
                code="UNSUPPORTED", message=f"Engine does not support {missing}", function_id=function_id,
            )
        state = cast(FunctionObservers, data.observe)
        epoch = self._connection_epoch
        rejection = state.policy_rejection
        if rejection is not None and rejection[0] == epoch:
            raise InvocationError(
                code=rejection[1], message="The owned policy-bearing registration failed", function_id=function_id,
            )
        return state.sent_epoch == epoch and state.effective_id is not None and state.released_epoch != epoch

    async def _policy_invocation_socket(
        self, function_id: str, data: RemoteFunctionData, namespace: str | None
    ) -> ClientConnection:
        """Wait for this registration's ack on the socket that will carry the call."""
        while not self._policy_registration_ready(function_id, data, namespace):
            self._policy_changed.clear()
            await self._policy_changed.wait()
        assert self._ws is not None
        return self._ws

    async def _invoke_remote(
        self,
        function_id: str,
        payload: Any,
        action: Any,
        metadata: Any,
        namespace: str | None,
        timeout_ms: int | None,
        activation: dict[str, Any] | None = None,
        on_sent: Callable[[], None] | None = None,
        invocation_id: str | None = None,
        policy: RemoteFunctionData | None = None,
        deadline: float | None = None,
        require_socket: bool = False,
    ) -> Any:
        """The routed path (SDK loop): an ``InvokeFunction`` through the engine.
        ``on_sent`` runs once the message went out; ``invocation_id`` is the id to
        send (a new one when ``None``)."""
        if self._fatal_error is not None:
            raise self._fatal_error
        timeout_ms = timeout_ms or self._options.invocation_timeout_ms
        expires_at = deadline if deadline is not None else self._loop.time() + timeout_ms / 1000.0

        def remaining_timeout() -> float:
            return max(0.0, expires_at - self._loop.time())

        fx_reference = self._fx_reference()
        ws = self._ws if fx_reference is not None or require_socket else None
        if policy is not None:
            try:
                ws = await asyncio.wait_for(
                    self._policy_invocation_socket(function_id, policy, namespace), timeout=remaining_timeout(),
                )
            except asyncio.TimeoutError:
                raise InvocationError(
                    code="TIMEOUT", message=f"invocation timed out after {timeout_ms}ms",
                    function_id=function_id, invocation_id=invocation_id,
                ) from None
            fx_reference = self._fx_reference()
            function_id = cast(str, policy.observe.effective_id)

        async def send_invocation(message: InvokeFunctionMessage) -> None:
            if policy is None and fx_reference is None and not require_socket:
                await self._send(message)
                return
            frame = self._prepare_json(message)
            await self._start_written()
            # Serialization and scheduling can run other code. Recheck at the
            # write, and never queue a policy call on a different connection.
            if ws is None or self._ws is not ws or not self._is_open() or (
                policy is not None and not self._policy_registration_ready(function_id, policy, namespace)
            ):
                raise InvocationError(
                    code="NOT_CONNECTED", message="Registration socket changed", function_id=function_id,
                )
            self._fx_reference()
            await self._send_json(ws, frame)

        caller, observe_depth = self._outgoing_observe_fields()
        observe_fields: dict[str, Any] = {
            "fx_context": fx_reference,
            "caller": CallerWire.model_validate(caller) if caller is not None else None,
            "observe_depth": observe_depth,
            "activation": ActivationWire.model_validate(activation) if activation is not None else None,
        }

        # Ordinary void remains fire-and-forget. A policy void must write on
        # the confirmed socket within the same deadline as the ack wait.
        if isinstance(action, CallActionVoid):
            message = InvokeFunctionMessage(
                function_id=function_id,
                data=payload,
                metadata=metadata,
                traceparent=self._inject_traceparent(),
                baggage=self._inject_baggage(),
                action=action,
                namespace=namespace,
                **observe_fields,
            )
            if policy is None and fx_reference is None:
                await send_invocation(message)
            else:
                try:
                    await asyncio.wait_for(send_invocation(message), timeout=remaining_timeout())
                except asyncio.TimeoutError:
                    raise InvocationError(
                        code="TIMEOUT", message=f"invocation timed out after {timeout_ms}ms",
                        function_id=function_id, invocation_id=invocation_id,
                    ) from None
            if on_sent is not None:
                on_sent()
            return None

        # Enqueue and default: send invocation_id, await response
        invocation_id = invocation_id or str(uuid.uuid4())
        future: asyncio.Future[Any] = self._loop.create_future()

        self._pending[invocation_id] = _PendingInvocation(
            future=future, function_id=function_id
        )

        try:
            enqueue_action: CallActionEnqueue | None = (
                action if isinstance(action, CallActionEnqueue) else None
            )

            message = InvokeFunctionMessage(
                function_id=function_id,
                data=payload,
                metadata=metadata,
                invocation_id=invocation_id,
                traceparent=self._inject_traceparent(),
                baggage=self._inject_baggage(),
                action=enqueue_action,
                namespace=namespace,
                **observe_fields,
            )
            # A backpressured write spends the same budget as the result wait.
            await asyncio.wait_for(send_invocation(message), timeout=remaining_timeout())
            if on_sent is not None:
                on_sent()

            return await asyncio.wait_for(future, timeout=remaining_timeout())
        except asyncio.TimeoutError:
            raise InvocationError(
                code="TIMEOUT",
                message=f"invocation timed out after {timeout_ms}ms",
                function_id=function_id,
                invocation_id=invocation_id,
            ) from None
        finally:
            # Drop the entry on every exit once it is registered: a failed or
            # cancelled send, a timeout, or the caller's await being cancelled
            # (e.g. an outer asyncio.wait_for shorter than this timeout), so a
            # late result finds nothing left to settle.
            self._pending.pop(invocation_id, None)
            held_send = self._held_sends.pop(invocation_id, None)
            if held_send is not None and not held_send.done():
                held_send.cancel()  # a held write still waiting: not sent late
            if not future.done():
                future.cancel()
            elif not future.cancelled():
                # A reply or disconnect may have settled it while the write was blocked.
                future.exception()

    # the local path

    def _local_invocation(self, call: _Request) -> _LocalInvocation:
        """The new invocation context, the values a local call works on, and
        the active set and deliver hook it starts with. A private function's
        input and metadata pass by reference, so its handler that returns its
        input reports it once (``output_is_input``). Any other function's
        handler gets copies, and its delivery a copy of the payload and the
        metadata as the caller passed them, taken here, at call start, when
        the call is delivered; a handler that returns its own copy unchanged
        reports the value once too (``_local_delivery``). The delivery sees stream refs as the caller
        passed them; the handler gets streams. A stream value passes as
        itself (a stream has one reader), without a pipe. Raises what
        copying the payload raises."""
        state = cast(FunctionObservers, call.state)
        if call.streams:
            # The rules the remote path's outbound walk applies (each stream passed once, ...).
            _streams.check_local_streams(call.payload)
        parent = current_context()
        caller: dict[str, Any] = dict(self._observe_host.identity())
        if parent is not None:
            caller["function_id"] = parent.function_id
            caller["invocation_id"] = parent.invocation_id
            grandparent = strip_caller(parent.caller)
            if grandparent:
                caller["parent"] = grandparent
        # The handler's metadata sidecar: its own copy, unless the function is private.
        metadata = call.metadata if state.private else _clone_value(call.metadata)
        ctx = ActiveInvocation(
            function_id=call.function_id,
            invocation_id=str(uuid.uuid4()),
            observe_depth=parent.observe_depth if parent is not None else 0,
            caller=caller,
            metadata=metadata,
            local_depth=(parent.local_depth if parent is not None else 0) + 1,
            client=self,
        )
        # Matched against the observers active when the call starts.
        local = _LocalInvocation(
            ctx=ctx, state=state, active=state.active, hook=self._deliver_hooks.get(call.function_id)
        )
        if state.private:
            local.call_input, local.call_metadata = call.payload, call.metadata
            given = call.payload
        else:
            if local.delivers:
                local.call_input, local.call_metadata = _clone_value(call.payload), _clone_value(call.metadata)
            given = _clone_value(call.payload)
        if call.streams:
            # The caller's InputStreams are the handler's now: sending one again fails, as after a
            # call through the engine (whose pump takes the source).
            given, local.sources = _streams.hand_off(given)
        local.input = self._materialize(given)
        local.metadata = metadata
        if call.streams or local.input is not call.payload:
            local.tracked = _streams.collect_streams(local.input, [])
            local.sinks = _streams.local_sinks(call.payload)
        return local

    def _local_delivery(
        self, call: _Request, local: _LocalInvocation, output: Any, handler_error: BaseException | None
    ) -> Delivery | None:
        """The delivery of a finished local call, or ``None`` when nothing
        observes it and it has no deliver hook."""
        if not local.delivers:
            return None
        if (
            handler_error is None
            and not local.state.private
            and output is local.input
            and isinstance(output, (dict, list))
            and same_data(local.call_input, local.input)
        ):
            # The handler returned its own copy of the input unchanged: the
            # call is delivered with the input it started with as its output,
            # so the report carries the value once (``output_is_input``).
            output = local.call_input
        return Delivery(
            local.state,
            Call(
                function_id=call.function_id,
                invocation_id=local.ctx.invocation_id,
                status="success" if handler_error is None else "error",
                input=local.call_input,
                output=output,
                error=_handler_error_body(handler_error) if handler_error is not None else None,
                caller=local.ctx.caller,
                metadata=local.call_metadata,
            ),
            handler_error,
            local.active,
            routed=False,
            started_at_ms=local.started_at_ms,
            duration_ms=(time.perf_counter() - local.t0) * 1000.0,
            observe_depth=local.ctx.observe_depth,
        )

    def _count_local(self, call: _Request, local: _LocalInvocation, ok: bool) -> None:
        """Counts a finished local call (``localinvocationstats``). Never raises."""
        try:
            self._reporter.record_local(call.function_id, ok, (time.perf_counter() - local.t0) * 1000.0)
        except Exception:
            log.exception("Failed to count a local invocation of %s", call.function_id)

    @staticmethod
    def _local_error(call: _Request, error: BaseException) -> InvocationError:
        """The error a failed local call raises: the remote path's shape."""
        body = _handler_error_body(error)
        failure = InvocationError(
            code=body["code"],
            message=body["message"],
            function_id=call.function_id,
            stacktrace=body.get("stacktrace"),
            details=body.get("details"),
        )
        failure.__cause__ = error
        return failure

    def _local_answer_error(
        self, call: _Request, error: BaseException, handler_error: BaseException | None
    ) -> InvocationError:
        """The error a local call raises: the handler's as :func:`_handler_error_body`
        reports it; a deliver hook's with the code of its ``ObserveRejection`` or
        ``InvocationError``."""
        if error is handler_error or not isinstance(error, (ObserveRejection, InvocationError)):
            return self._local_error(call, error)
        body = _answer_error_body(error)
        failure = InvocationError(
            code=body["code"],
            message=body["message"],
            function_id=call.function_id,
            stacktrace=body.get("stacktrace"),
            details=body.get("details"),
        )
        failure.__cause__ = error
        return failure

    def _local_result(self, call: _Request, value: Any) -> Any:
        """What the caller gets: a copy, or the value itself from a private function."""
        return value if cast(FunctionObservers, call.state).private else _clone_value(value)

    def _local_timeout(self, call: _Request, local: _LocalInvocation) -> InvocationError:
        return InvocationError(
            code="TIMEOUT",
            message=f"invocation timed out after {call.timeout_ms}ms",
            function_id=call.function_id,
            invocation_id=local.ctx.invocation_id,
        )

    async def _run_local(self, call: _Request, local: _LocalInvocation) -> Any:
        """A local call in its invocation context: the handler, then its
        delivery, inside the ``execute`` span. Returns what the caller gets
        back, or raises the :class:`InvocationError` it gets."""
        fn = cast(RemoteFunctionData, call.local)
        handler = cast(Callable[..., Awaitable[Any]], fn.handler)
        handler_error: BaseException | None = None
        try:
            with self._execute_span(
                call.function_id, local.input, None, None, fn.trace_payloads, fn.trace_error_details
            ) as outcome:
                output: Any = None
                try:
                    # Raw sources (async generators, files) in the result as InputStreams.
                    output = _streams.hand_back(
                        _streams.wrap_sources(await handler(local.input, local.metadata), _streams.StreamScan())
                    )
                except asyncio.CancelledError:
                    raise
                except BaseException as error:
                    handler_error = error
                delivery = self._local_delivery(call, local, output, handler_error)
                if delivery is None:
                    ok, value = handler_error is None, output if handler_error is None else handler_error
                else:
                    ok, value = await delivery.run_async(local.hook)
                self._count_local(call, local, ok)
                self._guard_local(local, ok, value)
                if not ok:
                    raise guard_exit(value)
                outcome.result = value
        except _TraceContextError as error:
            cause = original_error(error, (_TraceContextError,))
            raise self._local_answer_error(call, cause, handler_error) from cause
        return value

    @staticmethod
    def _guard_local(local: _LocalInvocation, ok: bool, value: Any) -> None:
        """The guard of a local call's streams (running loop); the streams the caller gets back are its own.
        A local call is never an observer activation (a call through an observer goes through the engine)."""
        if not local.tracked:
            return
        handed_back = {id(stream) for stream in _streams.collect_streams(value, [])} if ok else set()
        _streams.guard(
            [stream for stream in local.tracked if id(stream) not in handed_back],
            ok,
            value if ok else None,
            "" if ok else _streams._reason(original_error(value, (_TraceContextError,))),
        )

    @staticmethod
    def _settle_reason(error: BaseException | None) -> str:
        return "" if error is None else _streams._reason(original_error(error, (_TraceContextError,)))

    async def _invoke_local_async(self, call: _Request, local: _LocalInvocation | None = None) -> Any:
        """Runs the handler in-process on the calling loop (a sync handler on
        a thread of its own), with a copy of the payload, in a new invocation
        context, then its delivery; the same timeout and error shape as the
        remote path. Puts nothing on the wire when nobody observes the
        function."""
        if local is None:
            local = self._local_invocation(call)
        void = isinstance(call.action, CallActionVoid)
        details = cast(RemoteFunctionData, call.local).trace_error_details
        # The call's timeout bounds the handler and then the wait for its sinks (R4).
        deadline = asyncio.get_running_loop().time() + call.timeout_ms / 1000.0
        token = set_context(local.ctx)
        try:
            # The task copies this context: the handler (and the `execute`
            # span) run in the new invocation.
            task = asyncio.ensure_future(self._run_local(call, local))
        finally:
            reset_context(token)

        if void:

            def logged(t: asyncio.Future[Any]) -> None:
                if not t.cancelled() and (error := t.exception()) is not None:
                    if details:
                        log.error("Error invoking function %s: %r", call.function_id, error.__cause__)
                    else:
                        log.error(
                            "Error invoking function %s: %s", call.function_id, _error_type(error.__cause__ or error)
                        )

            # Kept alive until it ends; its error is logged.
            self._background.add(task)
            task.add_done_callback(self._background.discard)
            task.add_done_callback(logged)
            if local.sinks:
                sinks = local.sinks

                def settle(t: asyncio.Future[Any]) -> None:
                    error = None if t.cancelled() else t.exception()
                    result = t.result() if not t.cancelled() and error is None else None
                    _streams._spawn(
                        _streams.settle_local_sinks(
                            sinks, error is None, self._settle_reason(error), result, wait=False
                        )
                    )

                task.add_done_callback(settle)
            return None

        # Raced, not cancelled: like a remote handler, it runs to its end.
        loop = asyncio.get_running_loop()
        try:
            finished, _ = await asyncio.wait({task}, timeout=call.timeout_ms / 1000.0)
        except asyncio.CancelledError:
            if not details:
                # asyncio logs the failure of a task nobody awaits, with its traceback.
                task.add_done_callback(functools.partial(self._background_done, details=False))
            # The handler runs on: what it did not read aborts, and its writes to the caller's sinks fail.
            _streams.abort_sources(local.sources, "the call was cancelled", loop)
            if local.sinks:
                await _streams.settle_local_sinks(local.sinks, False, "the call was cancelled")
            raise
        if not finished:
            self._background.add(task)
            task.add_done_callback(functools.partial(self._background_done, details=details))
            failure = self._local_timeout(call, local)
            # What the handler did not read of its sources aborts, as a call's pipes do.
            _streams.abort_sources(local.sources, failure.message, loop)
            if local.sinks:
                await _streams.settle_local_sinks(local.sinks, False, failure.message)
            raise failure
        error = task.exception()
        if error is not None:
            _streams.abort_sources(local.sources, self._settle_reason(error), loop)
        if local.sinks:
            await self._settle_local_call_sinks(
                call,
                local,
                error,
                task.result() if error is None else None,
                max(0.0, deadline - asyncio.get_running_loop().time()),
            )
        if error is not None:
            raise error
        return self._local_result(call, task.result())

    async def _settle_local_call_sinks(
        self,
        call: _Request,
        local: _LocalInvocation,
        error: BaseException | None,
        result: Any = None,
        timeout: float | None = None,
    ) -> None:
        """R4 for a local call: it resolves once its sinks finished, and rejects with
        ``STREAM_ABORTED`` as soon as one was aborted (the open ones aborted with it),
        or with ``TIMEOUT`` (the open sinks aborted) when they did not finish within
        ``timeout`` seconds. Not for a sink the result hands back (see
        :func:`iii.streams.settle_local_sinks`). A call that fails on its sinks after
        its handler returned aborts its sources, as when the handler fails, and
        releases the sources of the ``result`` it drops."""
        try:
            await self._await_local_call_sinks(call, local, error, result, timeout)
        except Exception as failure:
            if error is None:
                _streams.abort_sources(local.sources, _streams._abort_reason(failure), asyncio.get_running_loop())
                _streams.release_inputs(result)
            raise

    async def _await_local_call_sinks(
        self,
        call: _Request,
        local: _LocalInvocation,
        error: BaseException | None,
        result: Any,
        timeout: float | None,
    ) -> None:
        """The wait of :meth:`_settle_local_call_sinks`: raises what the call fails with."""
        expired = self._local_timeout(call, local)
        try:
            finished = await _streams.settle_local_sinks(
                local.sinks, error is None, self._settle_reason(error), result, timeout, expired.message
            )
        except StreamAbortedError as aborted:
            if error is None:
                raise StreamAbortedError(aborted.reason, function_id=call.function_id) from _streams.cause_of(aborted)
            finished = True
        failed = _streams.local_sink_failure(local.sinks)
        if failed is not None:
            # The caller's own sink failed: that is why the call failed, whatever the handler did.
            raise StreamAbortedError(failed.reason, function_id=call.function_id) from _streams.cause_of(failed)
        if not finished and error is None:
            raise expired

    def _invoke_local_sync(self, call: _Request) -> Any:
        """``call()`` on the local path, from a thread: a sync handler and a
        sync deliver hook run on a thread of their own (in a copy of the
        caller's context) while the caller waits with the call's timeout, as
        the remote path does: on ``TIMEOUT`` the handler still runs to its
        end. An async handler runs on the SDK loop, and so does an async
        deliver hook."""
        if threading.current_thread() is self._thread:
            raise RuntimeError(
                "Cannot call sync SDK methods from the event loop thread. Use async handler methods instead."
            )
        fn = cast(RemoteFunctionData, call.local)
        void = isinstance(call.action, CallActionVoid)
        # The call's timeout bounds the handler and then the wait for its sinks (R4).
        deadline = time.monotonic() + call.timeout_ms / 1000.0
        # The copies and snapshots are taken here, at call start, on the caller's thread.
        local = self._local_invocation(call)
        if fn.call_sync is None:
            if void:
                # Fire-and-forget: the SDK loop runs it; the context travels along.
                self._schedule_on_loop(self._invoke_local_async(call, local))
                return None
            return self._run_on_loop(self._invoke_local_async(call, local))

        sync_handler = fn.call_sync
        done: concurrent.futures.Future[Any] = concurrent.futures.Future()

        def on_sdk_loop(coro: Coroutine[Any, Any, Any]) -> Any:
            return asyncio.run_coroutine_threadsafe(coro, self._loop).result()

        def run() -> None:
            set_context(local.ctx)
            handler_error: BaseException | None = None
            try:
                with self._execute_span(
                    call.function_id, local.input, None, None, fn.trace_payloads, fn.trace_error_details
                ) as outcome:
                    output: Any = None
                    try:
                        output = _streams.hand_back(
                            _streams.wrap_sources(sync_handler(local.input, local.metadata), _streams.StreamScan())
                        )
                    except BaseException as error:
                        # SystemExit, KeyboardInterrupt, ...: still a failed local invocation
                        handler_error = error
                    delivery = self._local_delivery(call, local, output, handler_error)
                    if delivery is None:
                        ok, value = handler_error is None, output if handler_error is None else handler_error
                    else:
                        ok, value = delivery.run_sync(local.hook, on_sdk_loop)
                    self._count_local(call, local, ok)
                    if local.tracked:
                        self._loop.call_soon_threadsafe(self._guard_local, local, ok, value)
                    if not ok:
                        raise guard_exit(value)
                    outcome.result = value
            except _TraceContextError as error:
                cause = original_error(error, (_TraceContextError,))
                done.set_exception(self._local_answer_error(call, cause, handler_error))
                if void and fn.trace_error_details:
                    log.error("Error invoking function %s: %r", call.function_id, cause)
                elif void:
                    log.error("Error invoking function %s: %s", call.function_id, _error_type(cause))
            else:
                done.set_result(value)

        # A copy of the caller's context: what the handler sets stays in it.
        threading.Thread(target=contextvars.copy_context().run, args=(run,), daemon=True).start()
        if void:
            if local.sinks:
                sinks = local.sinks

                def settle(f: concurrent.futures.Future[Any]) -> None:
                    error = f.exception()
                    result = f.result() if error is None else None
                    asyncio.run_coroutine_threadsafe(
                        _streams.settle_local_sinks(
                            sinks, error is None, self._settle_reason(error), result, wait=False
                        ),
                        self._loop,
                    )

                done.add_done_callback(settle)
            return None
        finished, _ = concurrent.futures.wait([done], timeout=call.timeout_ms / 1000.0)
        if not finished:
            failure = self._local_timeout(call, local)
            # What the handler did not read of its sources aborts, as a call's pipes do.
            _streams.abort_sources(local.sources, failure.message, self._loop)
            if local.sinks:
                asyncio.run_coroutine_threadsafe(
                    _streams.settle_local_sinks(local.sinks, False, failure.message), self._loop
                ).result()
            raise failure
        error = done.exception()
        if error is not None:
            _streams.abort_sources(local.sources, self._settle_reason(error), self._loop)
        if local.sinks:
            asyncio.run_coroutine_threadsafe(
                self._settle_local_call_sinks(
                    call,
                    local,
                    error,
                    done.result() if error is None else None,
                    max(0.0, deadline - time.monotonic()),
                ),
                self._loop,
            ).result()
        if error is not None:
            raise error
        return self._local_result(call, done.result())

    # observe: the observing side

    def observe(
        self,
        source: "str | ObserveSource | dict[str, Any]",
        target: "Target",
        options: "ObserverOptions | dict[str, Any] | None" = None,
    ) -> ObserverHandle:
        """Observes a function: when ``source`` runs, ``target`` runs. Every
        call of the source function that passes ``source["filters"]`` invokes
        ``target``, a registered function, with the ``Observed`` payload:
        the top-level fields plus what ``source["capture"]`` names that applies
        to the outcome (``input``, ``output`` or ``error``, ``caller``,
        ``metadata``). ``capture`` also decides which outcomes fire the target.
        The worker that hosts the source can decide otherwise
        in its ``on_observation_deliver``.

        Returns synchronously, also before the connection is up; the observer
        is replayed with the same id on every reconnect. The handle holds its
        id until its ``dispose()`` is called or the engine disposes it; the
        id is free again at once after that. An observer without
        ``max_fires`` or ``expires_in_ms`` that the engine disposed because
        this worker was away past its grace period (``OBSERVER_DISCONNECTED``)
        is not: it is observed again, with the same id, and goes ``pending``. Errors
        (``INVALID_ARGS``, ``INVALID_FILTER``, ``FORBIDDEN``,
        ``NOT_OBSERVABLE``, the rejection of the source's worker,
        ``UNSUPPORTED`` against an engine without observe) show up as state
        ``error`` and make ``ready()`` raise :class:`ObserveRejection`. An
        ``error`` answer to the handle's ``observe`` or to its replay after a
        reconnect is the engine's refusal and the handle's final answer: the
        engine holds no observer for it, it is not replayed, it holds its id
        until its ``dispose()``, and that ``dispose()`` sends nothing. An
        observer that moves to ``error`` after its answer stays held: it is
        replayed, and its ``dispose()`` sends an ``unobserve``.

        Args:
            source: What is observed: a function id, or ``function_id``,
                ``namespace``, ``args`` (read by the worker that hosts the
                function, validated against its ``args_format``),
                ``filters``, and ``capture``.
            target: The function to invoke: its id, or
                ``{"function_id": ..., "namespace": ...}``. Register it first;
                until then the observer stays ``pending``.
            options: ``id``, ``max_fires``, ``expires_in_ms``,
                ``max_in_flight``, ``metadata`` (the activation's metadata sidecar).

        Raises:
            ObserveRejection: ``INVALID_ARGS``: the source sends ``on`` or ``deliver``,
                removed in 0.26; ``capture`` decides which outcomes fire the target.
            ObserveRejection: ``OBSERVER_ID_CONFLICT``: a handle of this
                client holds the id. Nothing is sent, and that handle is untouched.
            ValueError: ``source["function_id"]`` or ``target`` missing.
            TypeError: The source, target or options are not JSON.

        Examples:
            >>> iii.observe("orders::create", "alerts::big-order")
            >>> iii.register_function("alerts::payment-failed", notify)
            >>> failures = iii.observe(
            ...     {"function_id": "payments::charge", "capture": ["error", "caller"],
            ...      "filters": {"input.amount": {"$gte": 500}}},
            ...     "alerts::payment-failed",
            ...     {"max_in_flight": 4},
            ... )
            >>> failures.ready()            # or: await failures.ready_async()
            >>> failures.dispose()
        """
        if isinstance(source, str):
            source = {"function_id": source}
        if not isinstance(source, dict):
            raise TypeError("observe: source must be a function id or a dict")
        function_id = source.get("function_id")
        if not isinstance(function_id, str) or not function_id.strip():
            raise ValueError("observe: source.function_id is required")
        target_id: Any = target.get("function_id") if isinstance(target, dict) else target
        if not isinstance(target_id, str) or not target_id.strip():
            raise ValueError("observe: target is required (the id of a registered function)")
        opts = cast("dict[str, Any]", options) if options is not None else {}
        observer_id = opts.get("id") or str(uuid.uuid4())
        if not isinstance(observer_id, str):
            raise TypeError("observe: options.id must be a string")
        if observer_id in self._observers:
            raise _observer_id_conflict(observer_id)
        # Removed in 0.26: refused, not dropped, as the engine refuses them. Dropped,
        # they would leave the default capture to fire the target on other outcomes
        # than the ones asked for.
        for removed in _REMOVED_SOURCE_FIELDS:
            if source.get(removed) is not None:
                raise ObserveRejection(
                    "INVALID_ARGS",
                    f"observe: `source.{removed}` was removed: `source.capture` decides which outcomes "
                    "fire the target and what it receives",
                )
        message = build_observe_message(
            observer_id,
            cast("dict[str, Any]", source),
            target,
            opts,
            lambda explicit, fid, field: self._invocation_namespace(explicit, fid, field),
        )
        self._prepare_json(message)
        handle = ObserverHandle(
            observer_id,
            message,
            self._dispose_observer,
            lambda: threading.current_thread() is self._thread,
            self._run_callback,
        )
        with self._observers_lock:
            # Of two threads racing past the check above, one loses here.
            if self._observers.setdefault(observer_id, handle) is not handle:
                raise _observer_id_conflict(observer_id)
            handle._order = next(self._order)
            try:
                self._loop.call_soon_threadsafe(self._after_observe, handle)
            except RuntimeError:
                pass  # shut down: it stays pending
        return handle

    def current_invocation(self) -> InvocationContext | None:
        """The invocation the calling code runs in (in every handler, remote or
        local), or ``None`` outside any handler.

        Examples:
            >>> def create_order(order):
            ...     inv = iii.current_invocation()  # function_id, invocation_id, caller, observe_depth
            ...     return {"id": inv.invocation_id if inv else None}
        """
        return public_context(current_context())

    # Internal: backing methods for items in the `iii.helpers` submodule.
    # These are renamed with a leading underscore so they don't appear on the
    # public `IIIClient` Protocol; callers use `iii.helpers.<name>(iii, ...)`.
    def pipe(self, buffer_size: int | None = None) -> Pipe:
        """Create a pipe owned by this worker: ``.output`` to write, ``.input`` to read.

        The explicit form of what a call does for each stream value. Pass one
        end in a call payload and use the other here; the worker that made the
        pipe stays connected until both ends attached. Blocks the calling
        thread; use :meth:`pipe_async` on an event loop.

        Args:
            buffer_size: Frames the engine buffers between the ends (its default when ``None``).

        Examples:
            >>> pipe = iii.pipe()
            >>> iii.call({"function_id": "files::count", "payload": {"body": pipe.input}, "action": CallAction.Void()})
            >>> async def send() -> None:
            ...     async with pipe.output as out:  # closed at the end: the reader sees the end
            ...         await out.write(b"data")
            >>> asyncio.run(send())
        """
        return self._run_on_loop(self.pipe_async(buffer_size))

    async def pipe_async(self, buffer_size: int | None = None) -> Pipe:
        """:meth:`pipe` on any event loop.

        Examples:
            >>> pipe = await iii.pipe_async()
            >>> _, result = await asyncio.gather(
            ...     write_report(pipe.output),
            ...     iii.call_async({"function_id": "files::process", "payload": {"body": pipe.input}}),
            ... )
        """
        writer_ref, reader_ref = await self._on_sdk_loop(self._create_pipe(buffer_size))
        return Pipe(
            input=InputStream._from_ref(reader_ref, self._stream_binding),
            output=OutputStream._from_ref(writer_ref, self._stream_binding),
        )

    def _get_worker_metadata(self) -> dict[str, Any]:
        try:
            sdk_version = version("iii-sdk")
        except Exception:
            sdk_version = "unknown"

        worker_name = self._worker_name()

        # One resolver, so the blank-namespace check cannot be bypassed by the
        # path that builds the metadata: a second copy of the precedence rule
        # is a second place for it to drift.
        namespace = self._worker_namespace()

        telemetry_opts = self._options.telemetry
        language = (
            (telemetry_opts.language if telemetry_opts else None)
            or os.environ.get("LANG", "").split(".")[0]
            or None
        )

        telemetry: dict[str, Any] = {
            "language": language,
            "project_name": (
                (telemetry_opts.project_name if telemetry_opts else None)
                or _detect_project_name()
            ),
            "framework": (telemetry_opts.framework if telemetry_opts else None) or "iii-py",
        }

        metadata: dict[str, Any] = {
            "runtime": "python",
            "version": sdk_version,
            "name": worker_name,
            "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
            "pid": os.getpid(),
            "namespace": namespace,
            "telemetry": telemetry,
            # Opts this connection into the observe messages and host delivery.
            "features": list(SDK_FEATURES),
        }
        # Optional, like the other SDKs: only send `isolation` and `description`
        # when set so the engine's `#[serde(default)]` fields stay absent otherwise.
        isolation = os.environ.get("III_ISOLATION")
        if isolation:
            metadata["isolation"] = isolation
        # Keep ceilings and tiers together under the existing registration field.
        if self._fx is not None:
            metadata["fx"] = dict(self._fx)
        if self._options.worker_description:
            metadata["description"] = self._options.worker_description
        return metadata

    async def _register_worker_metadata(self, ws: ClientConnection, metadata: dict[str, Any]) -> None:
        msg = InvokeFunctionMessage(
            function_id="engine::workers::register",
            data=metadata,
            traceparent=self._inject_traceparent(),
            baggage=self._inject_baggage(),
            action=CallActionVoid(),
        )
        await self._send_json(ws, self._prepare_json(msg))

    def _helpers_create_stream(self, stream_name: str, stream: IStream[Any]) -> None:
        """Internal shim backing :func:`iii.helpers.create_stream`.

        Public callers must use the free function from ``iii.helpers``.
        Registers 5 of the 6 ``IStream`` methods (``get``, ``set``, ``delete``,
        ``list``, ``list_groups``). The ``update`` method is **not** registered;
        atomic updates are handled by the engine's built-in stream update
        logic.
        """

        async def get_handler(data: Any) -> Any:
            input_data = StreamGetInput(**data) if isinstance(data, dict) else data
            return await stream.get(input_data)

        async def set_handler(data: Any) -> Any:
            input_data = StreamSetInput(**data) if isinstance(data, dict) else data
            result = await stream.set(input_data)
            return result.model_dump() if result else None

        async def delete_handler(data: Any) -> Any:
            input_data = StreamDeleteInput(**data) if isinstance(data, dict) else data
            result = await stream.delete(input_data)
            return result.model_dump() if result else None

        async def list_handler(data: Any) -> list[Any]:
            input_data = StreamListInput(**data) if isinstance(data, dict) else data
            return await stream.list(input_data)

        async def list_groups_handler(data: Any) -> list[str]:
            input_data = (
                StreamListGroupsInput(**data) if isinstance(data, dict) else data
            )
            return await stream.list_groups(input_data)

        self.register_function(f"stream::get({stream_name})", get_handler)
        self.register_function(f"stream::set({stream_name})", set_handler)
        self.register_function(f"stream::delete({stream_name})", delete_handler)
        self.register_function(f"stream::list({stream_name})", list_handler)
        self.register_function(
            f"stream::list_groups({stream_name})", list_groups_handler
        )


class CallAction:
    """Factory for creating call actions used with ``call()``.

    Examples:
        >>> from iii import CallAction
        >>> # The queue must be declared in the queue worker's queue_configs.
        >>> worker.call({'function_id': 'process', 'payload': {}, 'action': CallAction.Enqueue(queue='jobs')})
        >>> worker.call({'function_id': 'notify', 'payload': {}, 'action': CallAction.Void()})
    """

    @staticmethod
    def Enqueue(*, queue: str) -> CallActionEnqueue:
        """Route the invocation through a named queue for async processing.

        Args:
            queue: Name of the target queue.
        """
        return CallActionEnqueue(queue=queue)

    @staticmethod
    def Void() -> CallActionVoid:
        """Fire-and-forget routing. No response is returned."""
        return CallActionVoid()


TriggerAction = CallAction
"""Deprecated alias of :class:`CallAction`."""


def resolve_engine_url(address: str | None = None) -> str:
    """Resolve the engine address: explicit argument, then ``III_URL``, then
    :data:`DEFAULT_ENGINE_URL`.

    The supervisor that spawned this process -- ``iii compose``, a container
    runtime, systemd -- sets ``III_URL``, the same way it sets ``III_NAMESPACE``
    and ``III_WORKER_NAME``.
    """
    if address:
        return address
    from_env = os.environ.get("III_URL")
    if from_env:
        return from_env
    return DEFAULT_ENGINE_URL


def register_worker(address: str | None = None, options: InitOptions | None = None) -> III:
    """Register the worker with a iii instance, returns a connected worker client.

    Blocks up to 30 seconds for the WebSocket connection to be established.
    If the engine is not reachable in time, a warning is logged and the
    client is returned anyway; it keeps retrying in the background and
    flushes registrations once the engine accepted the connection. Use
    ``add_connection_state_listener`` to observe the actual transition.

    iii compose can set ``III_FX`` with a ``ceiling``, ``tiers``, or both.
    This call reads it once and sends the resolved configuration as ``fx``.
    ``InitOptions.fx`` can supply tiers only; if both sources supply tiers,
    ``III_FX`` wins and a warning is logged. Both sources are validated before
    the connection starts.

    Args:
        address: WebSocket URL of the III engine (e.g. ``ws://localhost:49134``). When omitted,
            resolves from ``III_URL`` and then ``DEFAULT_ENGINE_URL``.
        options: Optional configuration for worker name, timeouts, reconnection, and OTel.

    Returns:
        An III client instance (connected, or still connecting after the
        30s wait timed out).

    Raises:
        ConnectionError: If the connection fails or exceeds max retries.
        ValueError: If ``III_FX`` or ``InitOptions.fx`` is invalid.

    Examples:
        >>> from iii import register_worker, InitOptions
        >>> worker = register_worker()  # address from III_URL
        >>> other = register_worker('ws://localhost:49134', InitOptions(worker_name='my-worker'))
    """
    client = III(resolve_engine_url(address), options)
    try:
        client._wait_until_connected()
    except BaseException:
        # The caller gets no client to shut down: it leaves the process here.
        # A client still connecting after the wait is returned, and stays.
        remove_client(client)
        raise
    return client
