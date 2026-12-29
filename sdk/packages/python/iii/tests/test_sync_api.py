"""Tests for the synchronous public API."""

import asyncio
import json
import time
from types import SimpleNamespace
from typing import Any

import pytest

import iii.iii as iii_module
from iii import CallAction, InitOptions
from iii.iii import III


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


def test_iii_creates_background_thread(monkeypatch: pytest.MonkeyPatch) -> None:
    """III.__init__ should start a non-daemon background thread with an event loop."""
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    assert hasattr(client, "_loop")
    assert hasattr(client, "_thread")
    assert client._thread.is_alive()
    assert client._thread.daemon is False
    client.shutdown()


def test_register_worker_connects(monkeypatch: pytest.MonkeyPatch) -> None:
    """register_worker() should return an already-connected client."""
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    time.sleep(0.05)

    client._wait_until_connected()
    assert client.get_connection_state() == "connected"

    client.shutdown()


def test_shutdown_is_sync(monkeypatch: pytest.MonkeyPatch) -> None:
    """shutdown() should be a synchronous call."""
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    time.sleep(0.05)

    result = client.shutdown()
    assert result is None
    assert client.get_connection_state() == "disconnected"


def test_background_thread_stops_on_shutdown(monkeypatch: pytest.MonkeyPatch) -> None:
    """After shutdown(), the background thread should stop."""
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    time.sleep(0.05)

    thread = client._thread
    client.shutdown()

    assert not thread.is_alive()


def test_call_is_sync(monkeypatch: pytest.MonkeyPatch) -> None:
    """call() should be synchronous and return the result directly."""
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    time.sleep(0.05)

    def echo_handler(data: Any) -> Any:
        return {"echo": data}

    client.register_function("test.echo", echo_handler)
    time.sleep(0.05)

    result = client.call(
        {
            "function_id": "test.echo",
            "payload": {"hello": "world"},
            "action": CallAction.Void(),
        }
    )
    assert result is None

    client.shutdown()


def test_register_function_accepts_sync_handler(monkeypatch: pytest.MonkeyPatch) -> None:
    """register_function should accept plain sync functions."""
    ws = _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    time.sleep(0.05)

    def greet(data: Any) -> Any:
        return {"message": f"Hello, {data['name']}!"}

    ref = client.register_function("test.greet", greet)
    assert ref.id == "test.greet"
    time.sleep(0.05)

    reg_msgs = [m for m in ws.sent if m.get("type") == "registerfunction" and m.get("id") == "test.greet"]
    assert len(reg_msgs) == 1

    client.shutdown()


def test_register_function_accepts_async_handler(monkeypatch: pytest.MonkeyPatch) -> None:
    """register_function should still accept async functions."""
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    time.sleep(0.05)

    async def greet(data: Any) -> Any:
        return {"message": f"Hello, {data['name']}!"}

    ref = client.register_function("test.greet.async", greet)
    assert ref.id == "test.greet.async"

    client.shutdown()


def test_public_methods_are_sync(monkeypatch: pytest.MonkeyPatch) -> None:
    """call (and its alias trigger) and pipe should be sync."""
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())
    time.sleep(0.05)

    import inspect

    assert not inspect.iscoroutinefunction(client.call)
    assert not inspect.iscoroutinefunction(client.trigger)
    assert inspect.iscoroutinefunction(client.call_async)
    assert not inspect.iscoroutinefunction(client.pipe)
    assert inspect.iscoroutinefunction(client.pipe_async)

    client.shutdown()


def test_register_worker_is_sync() -> None:
    """register_worker() should be a synchronous function."""
    import inspect

    from iii import register_worker

    assert not inspect.iscoroutinefunction(register_worker)
