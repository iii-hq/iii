"""A call with a stream made while the worker is not connected waits for the
connection, within the timeout of the call."""

from __future__ import annotations

import asyncio
import threading
import time
from typing import Any

import pytest
from iii_helpers.observability import ReconnectionConfig
from observe_fake_engine import answers, invoke, loop_barrier, settle, wait_until

from iii import InputStream, InvocationError

FEATURES = ["fx.publication.v1", "observe.v1", "observe.v2"]
CB = "me::cb"
OTHER = "other::run"
SLOW_RECONNECT = ReconnectionConfig(initial_delay_ms=400, max_delay_ms=400, jitter_factor=0.0)


def answer_calls(frame: dict[str, Any]) -> list[dict[str, Any]] | None:
    if frame.get("type") != "invokefunction" or not frame.get("invocation_id"):
        return None
    result: Any = frame["data"]
    if frame["function_id"] == "engine::channels::create":
        ref = {"channel_id": "c", "access_key": "k"}
        result = {"writer": {**ref, "direction": "write"}, "reader": {**ref, "direction": "read"}}
    return [{"type": "invocationresult", "invocation_id": frame["invocation_id"], "result": result}]


def start(client: Any, payload: Any, function_id: str = OTHER, **fields: Any) -> Any:
    """A call under way: started, and at the point where it waits."""
    request = {"function_id": function_id, "payload": payload, "timeout_ms": 5000, **fields}
    future = asyncio.run_coroutine_threadsafe(client.call_async(request), client._loop)
    loop_barrier(client)
    return future


def test_a_stream_call_waits_for_the_connection(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine, reconnection_config=SLOW_RECONNECT)
    client.register_function(CB, lambda _: None)
    settle(client, engine)
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    call = start(client, {"body": InputStream.from_bytes(b"x")})
    result = call.result(5)
    assert result["body"] is not None
    calls = [f["function_id"] for f in engine.frames_of("invokefunction", 1)]
    assert calls == ["engine::workers::register", "engine::channels::create", OTHER]


def test_a_stream_call_waits_for_the_connection_only_for_its_timeout(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory(FEATURES)
    client = connect(engine)
    engine.stop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    begun = time.monotonic()
    with pytest.raises(InvocationError) as raised:
        client.call({"function_id": OTHER, "payload": {"body": InputStream.from_bytes(b"x")}, "timeout_ms": 300})
    assert (raised.value.code, raised.value.function_id) == ("TIMEOUT", OTHER)
    assert 0.25 < time.monotonic() - begun < 3


def test_a_stream_in_a_result_waits_for_the_connection(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine, reconnection_config=SLOW_RECONNECT)
    leave = threading.Event()

    def handler(_: Any) -> Any:
        assert leave.wait(5)
        return {"body": InputStream.from_bytes(b"x")}

    client.register_function(CB, handler)
    settle(client, engine)
    token = engine.frames_of("registerfunction")[0]["publication_id"]
    engine.deliver({
        "type": "functionregistered", "id": CB, "namespace": "default", "revision": 0,
        "local_dispatch": False, "observers": [], "publication_id": token,
    })
    engine.deliver(invoke(CB, {}, "entry"))
    loop_barrier(client)
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    leave.set()
    answer = wait_until(lambda: answers(engine, "entry"), what="the answer")[0]
    assert "error" not in answer, answer
    assert "body" in answer["result"]


def test_a_pipe_waits_for_the_connection(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine, reconnection_config=SLOW_RECONNECT)
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    assert client.pipe() is not None
