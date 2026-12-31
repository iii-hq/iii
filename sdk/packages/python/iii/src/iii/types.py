"""Type definitions for the III SDK."""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from typing import (
    TYPE_CHECKING,
    Any,
    Awaitable,
    Callable,
    Generic,
    Literal,
    Protocol,
    TypedDict,
    TypeGuard,
    TypeVar,
)

from iii_helpers.http import HttpInvocationConfig
from pydantic import BaseModel, ConfigDict

from .iii_constants import ConnectionStateCallback
from .iii_types import CallRequest, RegisterFunctionMessage, StreamChannelRef

if TYPE_CHECKING:
    from .streams import InputStream, OutputStream, Pipe

TInput = TypeVar("TInput")
TOutput = TypeVar("TOutput")


RemoteFunctionHandler = Callable[[Any], Awaitable[Any]]


class RemoteFunctionData(BaseModel):
    """Data for a remote function."""

    model_config = ConfigDict(arbitrary_types_allowed=True)

    message: RegisterFunctionMessage
    handler: RemoteFunctionHandler | None = None
    #: Observers of this function as the engine pushed them, local dispatch
    #: state and the deliver hook (an ``iii.observable.FunctionObservers``).
    observe: Any = None
    #: A sync handler, called in-process on a thread of its own by a local
    #: ``call()`` (``None`` for async handlers).
    call_sync: Callable[[Any, Any], Any] | None = None
    #: Holds back ``registerfunction`` until the engine advertised ``observe.v2``.
    needs_v2: bool = False
    #: Holds policy-bearing registrations until this socket's acknowledgment.
    needs_fx_function_policy: bool = False
    #: Decides from a call's input whether its payloads are recorded on its
    #: ``execute`` span (``None``: every call's); stays on this worker.
    trace_payloads: Callable[[Any], bool] | None = None
    #: Whether a failed call's error text is recorded on its ``execute`` span
    #: and logged, or only the error's type; stays on this worker.
    trace_error_details: bool = True


class Invocation(Generic[TOutput]):
    """Represents an invocation that can be resolved or rejected."""

    def __init__(self, future: asyncio.Future[TOutput]) -> None:
        self._future = future

    def resolve(self, value: TOutput) -> None:
        """Resolve the invocation with a value."""
        if not self._future.done():
            self._future.set_result(value)

    def reject(self, error: Exception) -> None:
        """Reject the invocation with an error."""
        if not self._future.done():
            self._future.set_exception(error)


class RemoteServiceFunctionData(BaseModel):
    """Data for a remote service function."""

    model_config = ConfigDict(arbitrary_types_allowed=True)

    message: RegisterFunctionMessage
    handler: RemoteFunctionHandler


class IIIClient(Protocol):
    """Protocol for III client implementations.

    Helper free functions live in :mod:`iii.helpers`.
    """

    def register_function(
        self,
        function_id: str,
        handler_or_invocation: RemoteFunctionHandler | HttpInvocationConfig,
        **options: Any,
    ) -> Any: ...

    def call(self, request: dict[str, Any] | CallRequest) -> Any: ...

    async def call_async(self, request: dict[str, Any] | CallRequest) -> Any: ...

    def trigger(self, request: dict[str, Any] | CallRequest) -> Any:
        """Call a function: :meth:`call` under its 0.25 name.

        .. deprecated:: 0.26.0
            Use :meth:`call`.
        """
        ...

    def pipe(self, buffer_size: int | None = None) -> Pipe: ...

    async def pipe_async(self, buffer_size: int | None = None) -> Pipe: ...

    def observe(self, source: Any, target: Any, options: Any = None) -> Any: ...

    def on_observer_added(self, function_id_or_hook: Any, hook: Any = ...) -> Any: ...

    def on_observer_removed(self, function_id_or_hook: Any, hook: Any = ...) -> Any: ...

    def on_observation_match(
        self, function_id: str, hook: Any = ..., *, observer: Any = None, call: Any = None
    ) -> Any: ...

    def on_observation_deliver(self, function_id: str, hook: Any = ...) -> Any: ...

    def observers(self, function_id: str) -> list[Any]: ...

    def is_observed(self, function_id: str, call: Any = None) -> bool: ...

    def current_invocation(self) -> Any: ...

    def add_connection_state_listener(self, handler: ConnectionStateCallback) -> Callable[[], None]: ...

    def shutdown(self) -> None: ...


@dataclass
class InternalHttpRequest:
    """HTTP request as the HTTP worker sends it: the body as a stream to read and the
    response as a stream to write.

    <!-- docs:internal -->
    """

    path_params: dict[str, str]
    query_params: dict[str, str | list[str]]
    body: Any
    headers: dict[str, str | list[str]]
    method: str
    response: OutputStream
    request_body: InputStream


class StreamResponse:
    """Streaming HTTP response written to the request's ``response`` :class:`~iii.OutputStream`.

    Set the status and headers before the first body byte. The HTTP worker
    reads them as the control messages ``{"type": "set_status", ...}`` and
    ``{"type": "set_headers", ...}``.
    """

    def __init__(self, writer: OutputStream) -> None:
        self._writer = writer

    async def status(self, status_code: int) -> None:
        await self._writer.send({"type": "set_status", "status_code": status_code})

    async def headers(self, headers: dict[str, str]) -> None:
        await self._writer.send({"type": "set_headers", "headers": headers})

    async def write(self, data: bytes | str) -> None:
        """Body bytes (``str`` is sent as UTF-8)."""
        await self._writer.write(data)

    @property
    def writer(self) -> OutputStream:
        """The response stream itself."""
        return self._writer

    async def close(self) -> None:
        """End the body. The handler that returns closes it too."""
        await self._writer.close()


@dataclass
class StreamRequest:
    """Incoming streaming request received by a function that serves a streaming HTTP route."""

    path_params: dict[str, str]
    query_params: dict[str, str | list[str]]
    body: Any
    headers: dict[str, str | list[str]]
    method: str
    request_body: InputStream


class StreamChannelRefDict(TypedDict):
    """Wire-shape of a :class:`StreamChannelRef` as it appears in raw payloads.

    Used as the narrowed type for :func:`is_channel_ref` so type checkers can
    validate ``value["channel_id"]`` style access after the guard passes.
    """

    channel_id: str
    access_key: str
    direction: Literal["read", "write"]


def is_channel_ref(value: Any) -> TypeGuard[StreamChannelRefDict]:
    """Check if a value looks like a StreamChannelRef.

    Returns a :class:`typing.TypeGuard` that narrows ``value`` to
    :class:`StreamChannelRefDict`, mirroring the TypeScript SDK's
    ``value is StreamChannelRef`` predicate.
    """
    return (
        isinstance(value, dict)
        and isinstance(value.get("channel_id"), str)
        and isinstance(value.get("access_key"), str)
        and value.get("direction") in {"read", "write"}
    )


def extract_channel_refs(data: Any) -> list[tuple[str, StreamChannelRef]]:
    """Extract all channel references from a nested value, returning ``(path, ref)`` tuples.

    Recursively walks ``dict`` and ``list`` structures. Dotted paths are
    used for object fields, bracketed indices for list elements (e.g.
    ``items[0].writer``). Mirrors the Rust SDK's ``extract_channel_refs``.
    """
    refs: list[tuple[str, StreamChannelRef]] = []
    _extract_refs_recursive(data, "", refs)
    return refs


def _extract_refs_recursive(
    data: Any, prefix: str, refs: list[tuple[str, StreamChannelRef]]
) -> None:
    if is_channel_ref(data):
        try:
            refs.append((prefix, StreamChannelRef(**data)))
        except Exception:
            pass
        return
    if isinstance(data, dict):
        for key, value in data.items():
            path = key if not prefix else f"{prefix}.{key}"
            _extract_refs_recursive(value, path, refs)
    elif isinstance(data, list):
        for idx, item in enumerate(data):
            path = f"[{idx}]" if not prefix else f"{prefix}[{idx}]"
            _extract_refs_recursive(item, path, refs)
