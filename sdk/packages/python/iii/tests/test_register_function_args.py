"""Tests for the string-id register_function() public API."""

import asyncio
import json
import time
import warnings
from collections.abc import Callable
from types import SimpleNamespace
from typing import Any

import pytest
from pydantic import BaseModel, Field

import iii.iii as iii_module
from iii import InitOptions
from iii.iii import III
from iii.iii_types import RegisterFunctionFormat

# ---------------------------------------------------------------------------
# FakeWs helpers
# ---------------------------------------------------------------------------

_CREATED_CLIENTS: list[III] = []


class FakeWebSocket:
    def __init__(self) -> None:
        self.sent: list[dict[str, Any]] = []
        self.state = SimpleNamespace(name="OPEN")
        self._closed = asyncio.Event()

    async def send(self, payload: str) -> None:
        self.sent.append(json.loads(payload))

    async def close(self) -> None:
        self.state = SimpleNamespace(name="CLOSED")
        self._closed.set()

    def __aiter__(self) -> "FakeWebSocket":
        return self

    async def __anext__(self) -> Any:
        # Like a real socket: the engine's hello first, then iteration blocks while open and ends on close.
        if not getattr(self, "_hello_sent", False):
            self._hello_sent = True
            return json.dumps({"type": "workerregistered", "worker_id": "fake"})
        await self._closed.wait()
        raise StopAsyncIteration


def _patch_ws(monkeypatch: pytest.MonkeyPatch) -> FakeWebSocket:
    ws = FakeWebSocket()

    async def fake_connect(_: str, **kwargs: object) -> FakeWebSocket:
        return ws

    monkeypatch.setattr(iii_module.websockets, "connect", fake_connect)
    monkeypatch.setattr("iii_helpers.observability.telemetry.init_otel", lambda **kwargs: None)
    monkeypatch.setattr("iii_helpers.observability.telemetry.attach_event_loop", lambda loop: None)
    monkeypatch.setattr(iii_module.III, "_register_worker_metadata", lambda self, ws, metadata: asyncio.sleep(0))
    return ws


def _make_client() -> III:
    client = III("ws://fake", InitOptions())
    _CREATED_CLIENTS.append(client)
    _wait_for(lambda: client.get_connection_state() == "connected", "fake WebSocket client to connect")
    return client


@pytest.fixture(autouse=True)
def _shutdown_created_clients() -> None:
    yield
    while _CREATED_CLIENTS:
        client = _CREATED_CLIENTS.pop()
        if client._thread.is_alive():
            client.shutdown()


def _wait_for(predicate: Callable[[], bool], what: str, timeout: float = 2.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.005)
    pytest.fail(f"timed out waiting for {what}")


def _registration_messages(ws: FakeWebSocket, function_id: str) -> list[dict[str, Any]]:
    return [m for m in ws.sent if m.get("type") == "registerfunction" and m.get("id") == function_id]


def _wait_for_registration(ws: FakeWebSocket, function_id: str) -> list[dict[str, Any]]:
    _wait_for(lambda: bool(_registration_messages(ws, function_id)), f"registration for {function_id}")
    return _registration_messages(ws, function_id)


# ---------------------------------------------------------------------------
# Two-arg register_function tests
# ---------------------------------------------------------------------------


def test_register_function_str_with_request_format(monkeypatch: pytest.MonkeyPatch) -> None:
    """register_function accepts a string id with explicit request_format kwarg."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    req_fmt = RegisterFunctionFormat(
        name="input",
        type="object",
        body=[
            RegisterFunctionFormat(name="name", type="string", required=True),
            RegisterFunctionFormat(name="age", type="number"),
        ],
    )

    async def handler(data: Any) -> Any:
        return data

    client.register_function("demo.with_args", handler, request_format=req_fmt)

    reg_msgs = _wait_for_registration(ws, "demo.with_args")
    assert len(reg_msgs) == 1

    sent_req_fmt = reg_msgs[0].get("request_format")
    assert sent_req_fmt is not None
    assert sent_req_fmt["name"] == "input"
    assert sent_req_fmt["type"] == "object"
    assert len(sent_req_fmt["body"]) == 2
    assert sent_req_fmt["body"][0]["name"] == "name"
    assert sent_req_fmt["body"][0]["required"] is True

    client.shutdown()


def test_register_function_str_with_both_formats(monkeypatch: pytest.MonkeyPatch) -> None:
    """register_function accepts explicit request_format and response_format kwargs."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    req_fmt = RegisterFunctionFormat(
        name="input",
        type="object",
        body=[
            RegisterFunctionFormat(name="query", type="string", required=True),
        ],
    )
    res_fmt = RegisterFunctionFormat(
        name="output",
        type="object",
        body=[
            RegisterFunctionFormat(
                name="items", type="array", items=RegisterFunctionFormat(name="item", type="string")
            ),
        ],
    )

    async def handler(data: Any) -> Any:
        return {"items": []}

    client.register_function(
        "demo.both_formats",
        handler,
        description="A search function",
        request_format=req_fmt,
        response_format=res_fmt,
        metadata={"version": "1"},
    )

    reg_msgs = _wait_for_registration(ws, "demo.both_formats")
    assert len(reg_msgs) == 1
    assert reg_msgs[0].get("description") == "A search function"
    assert reg_msgs[0].get("request_format") is not None
    assert reg_msgs[0].get("response_format") is not None
    assert reg_msgs[0]["response_format"]["body"][0]["type"] == "array"
    assert reg_msgs[0]["metadata"] == {"version": "1"}

    client.shutdown()


def test_register_function_str_minimal(monkeypatch: pytest.MonkeyPatch) -> None:
    """register_function with just a string id and handler — no formats sent when handler is untyped."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    async def handler(data: Any) -> Any:
        return data

    client.register_function("demo.minimal", handler)

    reg_msgs = _wait_for_registration(ws, "demo.minimal")
    assert len(reg_msgs) == 1
    assert "request_format" not in reg_msgs[0]
    assert "response_format" not in reg_msgs[0]

    client.shutdown()


def test_register_function_str_with_http_invocation_and_format(monkeypatch: pytest.MonkeyPatch) -> None:
    """register_function with string id + explicit request_format + HttpInvocationConfig."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    from iii_helpers.http import HttpInvocationConfig

    req_fmt = RegisterFunctionFormat(
        name="input",
        type="object",
        body=[
            RegisterFunctionFormat(name="payload", type="string"),
        ],
    )

    client.register_function(
        "external::with_format",
        HttpInvocationConfig(url="https://example.com/fn", method="POST"),
        request_format=req_fmt,
    )

    reg_msgs = _wait_for_registration(ws, "external::with_format")
    assert len(reg_msgs) == 1
    assert reg_msgs[0].get("invocation", {}).get("url") == "https://example.com/fn"
    assert reg_msgs[0].get("request_format") is not None
    assert reg_msgs[0]["request_format"]["name"] == "input"

    client.shutdown()


def test_register_function_format_importable_from_protocol() -> None:
    """RegisterFunctionFormat should be importable from iii.protocol."""
    from iii.protocol import RegisterFunctionFormat

    fmt = RegisterFunctionFormat(name="test", type="string")
    assert fmt.name == "test"


def test_register_function_input_not_exported() -> None:
    """RegisterFunctionInput is no longer part of the public iii surface."""
    import iii

    assert not hasattr(iii, "RegisterFunctionInput")


# ---------------------------------------------------------------------------
# Simplified string-id API with auto-extraction
# ---------------------------------------------------------------------------


class UserInput(BaseModel):
    name: str
    age: int = Field(description="Age in years")
    nickname: str | None = None


class UserOutput(BaseModel):
    message: str
    tags: list[str] = Field(default_factory=list)


def test_register_function_str_id_auto_extracts_formats(monkeypatch: pytest.MonkeyPatch) -> None:
    """Registering by string ID auto-extracts request/response formats from the handler."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    async def handler(data: UserInput) -> UserOutput:
        return UserOutput(message=f"Hello {data.name}")

    client.register_function("demo.auto", handler, description="Auto-extract demo")

    reg_msgs = _wait_for_registration(ws, "demo.auto")
    assert len(reg_msgs) == 1
    msg = reg_msgs[0]

    assert msg.get("description") == "Auto-extract demo"

    # Check request_format was auto-extracted as JSON Schema
    req_fmt = msg.get("request_format")
    assert req_fmt is not None
    assert req_fmt["$schema"] == "https://json-schema.org/draft/2020-12/schema"
    assert req_fmt["type"] == "object"
    assert req_fmt["title"] == "UserInput"
    assert "name" in req_fmt["properties"]
    assert "age" in req_fmt["properties"]
    assert "nickname" in req_fmt["properties"]
    assert req_fmt["properties"]["age"].get("description") == "Age in years"
    assert "name" in req_fmt["required"]
    assert "age" in req_fmt["required"]
    assert "nickname" not in req_fmt.get("required", [])

    # Check response_format was auto-extracted as JSON Schema
    res_fmt = msg.get("response_format")
    assert res_fmt is not None
    assert res_fmt["$schema"] == "https://json-schema.org/draft/2020-12/schema"
    assert res_fmt["type"] == "object"
    assert res_fmt["title"] == "UserOutput"
    assert "message" in res_fmt["properties"]
    assert "tags" in res_fmt["properties"]
    assert res_fmt["properties"]["tags"]["type"] == "array"

    client.shutdown()


def test_register_function_str_id_explicit_formats_override(monkeypatch: pytest.MonkeyPatch) -> None:
    """Explicit formats take priority over auto-extraction."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    explicit_req = {"type": "string", "title": "CustomInput"}
    explicit_res = {"type": "number", "title": "CustomOutput"}

    async def handler(data: UserInput) -> UserOutput:
        return UserOutput(message="hi")

    client.register_function(
        "demo.explicit",
        handler,
        request_format=explicit_req,
        response_format=explicit_res,
    )

    reg_msgs = _wait_for_registration(ws, "demo.explicit")
    assert len(reg_msgs) == 1
    msg = reg_msgs[0]

    # Explicit formats should be used, not auto-extracted ones
    assert msg["request_format"]["type"] == "string"
    assert msg["request_format"]["title"] == "CustomInput"
    assert msg["response_format"]["type"] == "number"
    assert msg["response_format"]["title"] == "CustomOutput"

    client.shutdown()


def test_register_function_str_id_no_annotations(monkeypatch: pytest.MonkeyPatch) -> None:
    """String ID with handler lacking type hints sends no formats."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    async def handler(data):
        return data

    client.register_function("demo.no_hints", handler)

    reg_msgs = _wait_for_registration(ws, "demo.no_hints")
    assert len(reg_msgs) == 1
    assert "request_format" not in reg_msgs[0]
    assert "response_format" not in reg_msgs[0]

    client.shutdown()


def test_register_function_str_id_with_metadata(monkeypatch: pytest.MonkeyPatch) -> None:
    """String ID supports metadata keyword argument."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    async def handler(data: str) -> str:
        return data

    client.register_function("demo.meta", handler, metadata={"version": "2.0"})

    reg_msgs = _wait_for_registration(ws, "demo.meta")
    assert len(reg_msgs) == 1
    assert reg_msgs[0]["metadata"] == {"version": "2.0"}

    # Verify primitive types were auto-extracted as JSON Schema
    assert reg_msgs[0]["request_format"]["$schema"] == "https://json-schema.org/draft/2020-12/schema"
    assert reg_msgs[0]["request_format"]["type"] == "string"
    assert reg_msgs[0]["response_format"]["$schema"] == "https://json-schema.org/draft/2020-12/schema"
    assert reg_msgs[0]["response_format"]["type"] == "string"

    client.shutdown()


def test_register_function_str_id_with_http_invocation(monkeypatch: pytest.MonkeyPatch) -> None:
    """String ID with HttpInvocationConfig doesn't attempt auto-extraction."""
    ws = _patch_ws(monkeypatch)
    client = _make_client()

    from iii_helpers.http import HttpInvocationConfig

    client.register_function(
        "demo.http",
        HttpInvocationConfig(url="https://example.com/fn", method="POST"),
        description="HTTP function",
    )

    reg_msgs = _wait_for_registration(ws, "demo.http")
    assert len(reg_msgs) == 1
    assert reg_msgs[0]["invocation"]["url"] == "https://example.com/fn"
    assert reg_msgs[0]["description"] == "HTTP function"
    # No auto-extraction since HttpInvocationConfig is not callable
    assert "request_format" not in reg_msgs[0]
    assert "response_format" not in reg_msgs[0]

    client.shutdown()


def test_register_function_dict_raises(monkeypatch: pytest.MonkeyPatch) -> None:
    """Dict-form register_function is no longer supported — must raise TypeError."""
    _patch_ws(monkeypatch)
    client = _make_client()

    async def handler(data: Any) -> Any:
        return data

    with pytest.raises(TypeError, match="function_id must be str"):
        client.register_function({"id": "demo.dict_removed"}, handler)

    client.shutdown()


def test_register_function_input_model_raises(monkeypatch: pytest.MonkeyPatch) -> None:
    """RegisterFunctionInput as first arg is no longer supported — must raise TypeError."""
    _patch_ws(monkeypatch)
    client = _make_client()

    async def handler(data: Any) -> Any:
        return data

    # RegisterFunctionInput used to be public; keep an import path for this negative test.
    from iii.iii_types import RegisterFunctionInput as _LegacyInput

    with pytest.raises(TypeError, match="function_id must be str"):
        client.register_function(_LegacyInput(id="demo.model_removed"), handler)

    client.shutdown()


def test_register_function_with_http_invocation_warns_deprecation(monkeypatch: pytest.MonkeyPatch) -> None:
    """HttpInvocationConfig emits the iii-http-functions FutureWarning at the caller's line."""
    _patch_ws(monkeypatch)
    client = _make_client()

    from iii_helpers.http import HttpInvocationConfig

    with pytest.warns(FutureWarning, match=r"HttpInvocationConfig is deprecated \(iii-http-functions\)") as record:
        client.register_function("demo.deprecated_http", HttpInvocationConfig(url="https://example.com/fn"))

    assert len(record) == 1
    assert record[0].filename == __file__
    assert "https://iii.dev/docs/upgrading/migrate-from-http-functions" in str(record[0].message)

    async def handler(data: Any) -> Any:
        return data

    with warnings.catch_warnings():
        warnings.simplefilter("error", FutureWarning)
        client.register_function("demo.local_handler", handler)

    client.shutdown()
