"""``fn``: typed registration of a handler defined at module level.

A definition runs before any client exists. The process keeps its
definitions: each client registers every one of them when it is made, and a
definition made while clients exist registers on each of them. A
definition sends the same ``registerfunction`` message as
``register_function``. A handler whose first parameter is a Pydantic model
gets the payload as that model.

The inferred id is ``<worker name>::<handler name>``. The worker name is the
top-level ``name`` of the nearest ``iii.worker.yaml`` at or above the folder of
the program (``__main__.__file__``). ``III_WORKER_NAME`` does not change it.
"""

from __future__ import annotations

import copy
import functools
import inspect
import json
import logging
import re
import sys
import threading
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, TypeVar, get_origin, overload

from pydantic import BaseModel

from . import _wire_json
from ._interface import WORKER_FILE
from .errors import InvocationError
from .format_utils import python_type_to_format, resolve_hint
from .iii_types import RegisterFunctionFormat, RegisterFunctionMessage
from .invocation_context import add_client, clients
from .observable import is_async_callable
from .observe_wire import snapshot
from .payload_function_ref import PayloadFunctionRef

if TYPE_CHECKING:
    from .function_ref import FunctionRef
    from .iii import III

log = logging.getLogger("iii.fn")

H = TypeVar("H", bound=Callable[..., Any])

#: A part of an inferred id (the spec's `FunctionId`: `^[A-Za-z0-9_-]+(::[A-Za-z0-9_-]+)+$`),
#: the same rule in every SDK and in the scan of `fx::check`.
_ID_PART = re.compile(r"[A-Za-z0-9_-]+")


@dataclass(frozen=True)
class _Definition:
    function_id: str
    #: What the clients register: the handler, with its input model applied.
    handler: Callable[..., Any]
    options: dict[str, Any]

    def register(self, client: III) -> FunctionRef:
        return client.register_function(self.function_id, self.handler, **self.options)


def _is_model(hint: Any) -> bool:
    try:
        return isinstance(hint, type) and issubclass(hint, BaseModel)
    except TypeError:  # a generic alias on Python 3.10
        return False


def _hints_owner(handler: Callable[..., Any]) -> Callable[..., Any]:
    """The function whose annotations and globals describe ``handler``: the
    function of a ``functools.partial``, the bound ``__call__`` of a callable
    object."""
    while isinstance(handler, functools.partial):
        handler = handler.func
    call: Callable[..., Any] | None = getattr(handler, "__call__", None)
    return handler if inspect.isroutine(handler) or call is None else call


def _typed(handler: Callable[..., Any]) -> Callable[..., Any]:
    """The handler, given the payload as the model of its first parameter.

    The input type is resolved at the first call, so a model defined after the
    handler counts. The wrapper has the signature of the handler (so the
    ``metadata`` argument stays as it is) and the hints of its function (for
    the schemas), also when its input has no annotation.
    """
    owner = _hints_owner(handler)
    try:
        signature = inspect.signature(handler)
    except (TypeError, ValueError):
        return handler
    first = next(iter(signature.parameters.values()), None)
    hint: inspect.Parameter | None = None
    if (
        first is not None
        and first.kind in (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)
        and first.annotation is not inspect.Parameter.empty
    ):
        hint = first
    elif owner is handler:
        return handler  # nothing to convert, and its own hints are readable
    #: The conversion once resolved; empty until then.
    resolved: list[Callable[[Any], Any] | None] = []

    def payload(data: Any) -> Any:
        if hint is None:
            return data  # no input annotation: the wrapper only carries the hints
        if not resolved:
            try:
                annotation = resolve_hint(owner, hint.name, hint.annotation)
            except Exception:
                return data  # not resolved yet: tried again on the next call
            if _is_model(annotation):
                def validate_model(value: Any) -> Any:
                    return value if isinstance(value, annotation) else annotation.model_validate(value)

                resolved.append(validate_model)
            elif (get_origin(annotation) or annotation) is PayloadFunctionRef:
                resolved.append(PayloadFunctionRef)
            else:
                resolved.append(None)
        convert = resolved[0]
        return data if convert is None else convert(data)

    wrapper: Callable[..., Any]
    if is_async_callable(handler):

        async def typed_async(data: Any, *args: Any, **kwargs: Any) -> Any:
            return await handler(payload(data), *args, **kwargs)

        wrapper = typed_async
    else:

        def typed(data: Any, *args: Any, **kwargs: Any) -> Any:
            return handler(payload(data), *args, **kwargs)

        wrapper = typed
    functools.update_wrapper(wrapper, owner)
    # `inspect.signature` reads this before `__wrapped__`: the handler's own.
    setattr(wrapper, "__signature__", signature)
    return wrapper


#: The definitions of the process, in the order they were made.
_DEFINITIONS: list[_Definition] = []
#: Held while a client joins and while a definition is made: each pair of a
#: client and a definition registers once.
_LOCK = threading.Lock()


def attach(client: III) -> None:
    """A new client joins the clients of the process and registers every definition."""
    with _LOCK:
        add_client(client)
        for definition in _DEFINITIONS:
            try:
                definition.register(client)
            except Exception:
                # Checked when it was defined: only an unexpected error comes here.
                log.exception("fn: %s did not register", definition.function_id)


# ---------------------------------------------------------------------------
# The worker name
# ---------------------------------------------------------------------------

_NULLS = frozenset({"", "~", "null", "Null", "NULL"})
_DOUBLE = re.compile(r'"((?:[^"\\]|\\.)*)"[ \t]*(?:#.*)?')
_SINGLE = re.compile(r"'((?:[^']|'')*)'[ \t]*(?:#.*)?")
_COMMENT = re.compile(r"(?:^|[ \t])#")
#: A top-level `name` key, as the Node, Go and Rust readers take it.
_NAME_KEY = re.compile(r"name[ \t]*:((?:[ \t].*)?)")


def _plain(raw: str) -> str | None:
    value = _COMMENT.split(raw, maxsplit=1)[0].rstrip(" \t")
    if value in _NULLS:
        return None
    # A flow collection, a block scalar, an alias, a tag or a mapping: not a
    # plain scalar.
    if value[0] in "[]{}|>*&!%@`," or value.startswith(("- ", "? ")) or ": " in value or value.endswith(":"):
        return None
    return value


def _continues(lines: list[str]) -> bool:
    """The next line with content is indented: the value goes on there."""
    for line in lines:
        content = line.strip(" \t")
        if content and not content.startswith("#"):
            return line[0] in " \t"
    return False


def manifest_name(text: str) -> str | None:
    """The top-level ``name`` of an ``iii.worker.yaml``: a plain or quoted scalar
    on its own line. ``None`` when there is none, or it is another form."""
    lines = text.splitlines()
    for index, line in enumerate(lines):
        key = _NAME_KEY.fullmatch(line)
        if key is None:
            continue  # another key, an indented line, or `name:x` (one scalar)
        raw = key.group(1).strip(" \t")
        if raw.startswith('"'):
            double = _DOUBLE.fullmatch(raw)
            if double is None:
                return None
            try:
                value: str = json.loads(f'"{double.group(1)}"')
            except ValueError:
                return None
            return value
        if raw.startswith("'"):
            single = _SINGLE.fullmatch(raw)
            return single.group(1).replace("''", "'") if single else None
        plain = _plain(raw)
        if plain is None or _continues(lines[index + 1 :]):
            return None
        return plain
    return None


def _entry_folder() -> Path | None:
    """The folder of the program (``__main__.__file__``), with links resolved.
    A program with no file (``-c``, the REPL, ``<stdin>``) has no folder."""
    main = sys.modules.get("__main__")
    file = getattr(main, "__file__", None)
    if not isinstance(file, str) or not file or (file.startswith("<") and file.endswith(">")):
        return None
    return Path(file).resolve().parent


def find_manifest(start: Path) -> Path | None:
    """The nearest ``iii.worker.yaml`` at or above ``start``."""
    folder = start
    while True:
        manifest = folder / WORKER_FILE
        if manifest.is_file():
            return manifest
        if folder.parent == folder:
            return None
        folder = folder.parent


class _NoInferredId(ValueError):
    pass


def _worker_name() -> str:
    start = _entry_folder()
    if start is None:
        raise _NoInferredId("the program has no file (`__main__.__file__`) to find iii.worker.yaml from")
    manifest = find_manifest(start)
    if manifest is None:
        raise _NoInferredId(f"no {WORKER_FILE} at or above {start}")
    try:
        text = manifest.read_text(encoding="utf-8-sig")
    except (OSError, UnicodeDecodeError) as error:
        raise _NoInferredId(f"{manifest} cannot be read ({error})") from None
    name = manifest_name(text)
    if name is None:
        raise _NoInferredId(f"{manifest} has no top-level `name` written as a plain or quoted text")
    if "." in name:
        raise _NoInferredId(f"the worker name {name!r} of {manifest} has a `.`")
    if not _ID_PART.fullmatch(name):
        raise _NoInferredId(f"the worker name {name!r} of {manifest} is not a part of a function id")
    return name


def _inferred_id(handler: Callable[..., Any]) -> str:
    name = getattr(handler, "__name__", None)
    named = isinstance(name, str) and name.isidentifier()
    try:
        if not isinstance(name, str) or not named:
            shown = repr(name) if isinstance(name, str) else f"a {type(handler).__name__}"
            raise _NoInferredId(f"the handler {shown} has no name")
        if not _ID_PART.fullmatch(name):
            raise _NoInferredId(f"the handler name {name!r} is not a part of a function id")
        worker = _worker_name()
    except _NoInferredId as error:
        example = f"<worker>::{name}" if named and _ID_PART.fullmatch(str(name)) else "<worker>::<name>"
        raise ValueError(f'@fn needs function_id: {error}. Pass @fn(function_id="{example}")') from None
    return f"{worker}::{name}"


# ---------------------------------------------------------------------------
# fn
# ---------------------------------------------------------------------------


def _resolve_format(value: Any) -> Any:
    return python_type_to_format(value) if isinstance(value, type) else value


def _kept_options(function_id: str, options: dict[str, Any]) -> dict[str, Any]:
    """The options as every client registers them: checked now, for the errors
    ``register_function`` would raise, and copied, so a later change of the
    caller's objects reaches no client."""
    args_format = options["args_format"]
    resolved_args = snapshot(_resolve_format(args_format), "args_format") if args_format is not None else None
    message = RegisterFunctionMessage(
        id=function_id,
        description=options["description"],
        metadata=options["metadata"],
        request_format=options["request_format"],
        response_format=options["response_format"],
        args_format=resolved_args,
    )
    from . import iii as _client  # imports this module: read when a function is defined

    _client._trace_payloads_rule(options["trace_payloads"])
    _client._check_trace_error_details(options["trace_error_details"])
    # With fx.publication.v1 the registration goes out only with a publication_id.
    tagged = message.model_copy(update={"publication_id": _client._PUBLICATION_ID_SIZE_PROBE})
    try:
        payload = _wire_json.dumps(tagged.model_dump(by_alias=True, exclude_none=True))
    except (TypeError, ValueError) as error:
        raise TypeError(f"@fn {function_id}: the options are not JSON: {error}") from None

    size, limit = len(payload.encode("utf-8")), _client._MAX_JSON_OUTBOUND_BYTES
    if size > limit:
        # A client checks again with the schemas and effects it adds.
        raise InvocationError(
            code="payload_too_large",
            message=f"@fn {function_id}: the registration is {size} bytes; the limit is {limit} bytes",
        )
    kept = copy.deepcopy({key: options[key] for key in ("metadata", "request_format", "response_format")})
    return {**options, **kept, "args_format": resolved_args}


def _define(handler: H, function_id: str | None, options: dict[str, Any]) -> H:
    if not callable(handler):
        raise TypeError(f"@fn takes a function, got {type(handler).__name__}")
    if function_id is None:
        function_id = _inferred_id(handler)
    elif not isinstance(function_id, str):
        raise TypeError(f"function_id must be str, got {type(function_id).__name__}")
    elif not function_id.strip():
        raise ValueError("function_id is empty")
    definition = _Definition(function_id, _typed(handler), _kept_options(function_id, options))
    with _LOCK:
        if any(known.function_id == function_id for known in _DEFINITIONS):
            raise ValueError(f"function id '{function_id}' already registered")
        registered: list[FunctionRef] = []
        try:
            for client in clients():
                registered.append(definition.register(client))
        except BaseException:
            for ref in registered:
                ref.unregister()
            raise
        _DEFINITIONS.append(definition)
    return handler


@overload
def fn(
    handler: H,
    /,
    *,
    function_id: str | None = None,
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
) -> H: ...
@overload
def fn(
    handler: None = None,
    /,
    *,
    function_id: str | None = None,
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
) -> Callable[[H], H]: ...
def fn(
    handler: Callable[..., Any] | None = None,
    /,
    *,
    function_id: str | None = None,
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
) -> Any:
    """Define a function of the worker: every client of the process registers it.

    Use it bare (``@fn``) or with options (``@fn(...)``). The options are the
    keyword options of :meth:`III.register_function`, plus ``function_id``.
    Each client registers the function when it is made, and a definition made
    while clients exist registers on each of them, with the same
    ``registerfunction`` message as ``register_function``.

    The id is ``function_id``, else ``<worker name>::<handler name>``: the
    worker name is the top-level ``name`` of the nearest ``iii.worker.yaml``
    at or above the folder of the program (``__main__.__file__``), and the
    handler name is its ``__name__``. ``III_WORKER_NAME`` does not change it.

    The schemas, each on its own: ``request_format`` / ``response_format``,
    else the handler's type hints, else ``request`` / ``response`` of the
    function's entry in ``interface.json``.

    When the first parameter of the handler is a Pydantic model, the handler
    gets the payload as that model (a payload that does not validate fails
    the call). ``register_function`` passes the payload as it is.

    Args:
        handler: The handler, sync or async, as ``register_function`` takes it.
        function_id: The id. Required for a handler with no name (a
            ``lambda``), with no ``iii.worker.yaml``, or when the worker name
            or the handler name is not ``[A-Za-z0-9_-]+``. Only checked to be
            a non-empty string.
        description: Human-readable description of what the function does.
        metadata: Arbitrary metadata attached to the function.
        request_format: Schema of the input.
        response_format: Schema of the result.
        args_format: JSON Schema (or a Pydantic model) of the observers' ``args``.
        private: Only this worker may call the function.
        observable: ``False``: nobody may observe the function.
        local_dispatch: Allow in-process dispatch for ordinary functions.
        trace_payloads: ``False``: no call's input or output is recorded on
            the function's ``execute`` span. A synchronous callable decides
            per call: it gets the payload as it arrived, before the model of
            the handler's first parameter.
        trace_error_details: ``False``: a failed call leaves only its error's
            type (its code when it carries one, else its class), and none of
            its text, on the function's ``execute`` span and in what the SDK
            logs of the failure.

    Returns:
        The handler as it is (``@fn``), or a decorator that returns it
        (``@fn(...)``).

    Raises:
        TypeError: The handler is not callable, ``function_id`` is not a
            string, an option is not JSON, ``trace_payloads`` is neither a
            bool nor a synchronous callable, or ``trace_error_details`` is not
            a bool.
        ValueError: The id is empty, already defined or registered on a
            client of the process, or cannot be inferred: the message says
            to pass ``function_id``.
        InvocationError: ``payload_too_large``: the registration is over
            the message limit.

    Examples:
        >>> from pydantic import BaseModel
        >>> from iii import fn
        >>> class Greet(BaseModel):
        ...     name: str
        >>> @fn(description="Greet a user")
        ... async def greet(data: Greet) -> str:
        ...     return f"Hello, {data.name}!"

        >>> fn(lambda data: data, function_id="echo::echo")
    """
    options: dict[str, Any] = {
        "description": description,
        "metadata": metadata,
        "request_format": request_format,
        "response_format": response_format,
        "args_format": args_format,
        "private": private,
        "observable": observable,
        "local_dispatch": local_dispatch,
        "trace_payloads": trace_payloads,
        "trace_error_details": trace_error_details,
    }
    if handler is not None:
        return _define(handler, function_id, options)

    def decorator(decorated: H) -> H:
        return _define(decorated, function_id, options)

    return decorator
