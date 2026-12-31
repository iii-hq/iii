"""What the worker's code sends at the start of a connection goes out after the
registrations.

The registrations go out when the SDK reads the engine's ``workerregistered``
(the hello). A call that reached the engine before them could run a function
that calls this worker back and find ``function_not_found``.
"""

from __future__ import annotations

import asyncio
import time
from typing import Any

import pytest
from observe_fake_engine import FakeEngine, answers, invoke, loop_barrier, observer_added, settle, wait_until
from test_stream_connection import SLOW_RECONNECT, answer_calls, start

from iii import InvocationError

FEATURES = ["fx.publication.v1", "fx.function-policy.v1", "observe.v1", "observe.v2", "observe.capture"]
CB = "me::cb"
OTHER = "other::run"


def hello(engine: FakeEngine, features: list[str] | None = FEATURES) -> None:
    frame: dict[str, Any] = {"type": "workerregistered", "worker_id": "w", "reattach_token": "t"}
    if features is not None:
        frame["features"] = features
    engine.deliver(frame)


def order(engine: FakeEngine, connection: int = 0) -> list[tuple[str, Any]]:
    """The registrations, observes and calls of a connection, in the order they arrived."""
    out: list[tuple[str, Any]] = []
    for frame in engine.frames(connection):
        if frame.get("function_id") == "engine::workers::register":
            continue
        if frame["type"] == "registerfunction":
            out.append(("register", frame["id"]))
        elif frame["type"] in ("observe", "unobserve"):
            out.append((frame["type"], frame["id"]))
        elif frame["type"] == "invokefunction":
            out.append(("call", frame["data"]))
    return out


VOID = {"action": {"type": "void"}}


def test_a_call_before_the_hello_follows_the_registrations(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(CB, lambda _: None)
    calls = [start(client, 1), start(client, 2, **VOID), start(client, 3, CB), start(client, 4)]
    settle(client, engine)
    assert order(engine) == []
    hello(engine)
    assert [call.result(5) for call in calls] == [1, None, 3, 4]
    assert order(engine) == [("register", CB), ("call", 1), ("call", 2), ("call", 3), ("call", 4)]


def test_calls_and_observes_before_the_hello_keep_their_order(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(CB, lambda _: None)
    first = start(client, 1)
    client.observe({"function_id": OTHER}, CB, {"id": "o1"})
    second = start(client, 2)
    client.observe({"function_id": OTHER}, CB, {"id": "o2"})
    loop_barrier(client)
    hello(engine)
    assert (first.result(5), second.result(5)) == (1, 2)
    settle(client, engine)
    assert order(engine) == [("register", CB), ("call", 1), ("observe", "o1"), ("call", 2), ("observe", "o2")]


def test_frames_made_while_disconnected_follow_the_registrations(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine, reconnection_config=SLOW_RECONNECT)
    client.register_function(CB, lambda _: None)
    old = client.observe({"function_id": OTHER}, CB, {"id": "old"})
    gone = client.observe({"function_id": OTHER}, CB, {"id": "gone"})
    settle(client, engine)
    engine.features = "silent"
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    first = start(client, 1)
    client.observe({"function_id": OTHER}, CB, {"id": "new"})
    gone.dispose()
    second = start(client, 2, **VOID)
    wait_until(lambda: len(engine.sockets) == 2 and client._is_open(), what="the reconnect")
    settle(client, engine)
    assert order(engine, 1) == []
    hello(engine)
    assert (first.result(5), second.result(5)) == (1, None)
    settle(client, engine)
    assert old.id == "old"
    assert order(engine, 1) == [
        ("register", CB), ("observe", "old"), ("call", 1), ("observe", "new"), ("unobserve", "gone"), ("call", 2),
    ]


def test_a_call_ready_with_the_hello_follows_the_registrations(engine_factory: Any, connect: Any) -> None:
    # The call's task is ready before the SDK handles the hello and runs right after it.
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(CB, lambda _: None)
    held = start(client, 1)

    async def race() -> Any:
        call = asyncio.ensure_future(client.call_async({"function_id": OTHER, "payload": 2, "timeout_ms": 5000}))
        client._on_engine_features(FEATURES)
        return await call

    assert client._run_on_loop(race()) == 2
    assert held.result(5) == 1
    assert order(engine) == [("register", CB), ("call", 1), ("call", 2)]


def test_a_call_waits_for_a_registration_still_being_written(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(CB, lambda _: None)
    loop_barrier(client)
    real_send_json = client._send_json
    release = asyncio.Event()

    async def slow_registration(ws: Any, payload: str) -> None:
        if '"registerfunction"' in payload:
            await release.wait()
        await real_send_json(ws, payload)

    client._send_json = slow_registration
    hello(engine)
    wait_until(lambda: client._registered_on_connection, what="workerregistered")
    call = start(client, 1)
    engine.deliver(invoke(CB, {}, "answer"))
    time.sleep(0.1)
    assert order(engine) == [] and answers(engine, "answer") == []
    client._loop.call_soon_threadsafe(release.set)
    assert call.result(5) == 1
    assert order(engine) == [("register", CB), ("call", 1)]


def test_an_answer_waits_for_the_hello(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(CB, lambda _: "done")
    engine.deliver(invoke(CB, {}, "early"))
    wait_until(lambda: client._queue, what="the answer")
    call = start(client, 1)
    assert answers(engine, "early") == []
    hello(engine)
    assert call.result(5) == 1
    frames = [f["type"] for f in engine.frames() if f.get("function_id") in (CB, OTHER) or f.get("id") == CB]
    assert frames == ["registerfunction", "invocationresult", "invokefunction"]


def test_the_wait_for_the_hello_counts_in_the_timeout(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    client = connect(engine, wait_registered=False)
    begun = time.monotonic()
    with pytest.raises(InvocationError) as raised:
        client.call({"function_id": OTHER, "payload": 1, "timeout_ms": 200})
    assert raised.value.code == "TIMEOUT"
    assert time.monotonic() - begun < 2
    # The call whose caller left does not go out late.
    hello(engine)
    wait_until(lambda: client._registered_on_connection, what="workerregistered")
    settle(client, engine)
    assert order(engine) == []


def test_calls_go_out_without_a_hello_after_a_while(
    engine_factory: Any, connect: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("iii.iii._HELLO_WARN_AFTER_S", 0.3)
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(CB, lambda _: None)
    calls = [start(client, 1), start(client, 2, CB, **VOID), start(client, 3, CB)]
    client.observe({"function_id": OTHER}, CB, {"id": "o1"})
    assert [call.result(5) for call in calls] == [1, None, 3]
    begun = time.monotonic()
    assert client.call({"function_id": OTHER, "payload": 4, "timeout_ms": 5000}) == 4
    assert time.monotonic() - begun < 0.3
    assert order(engine) == [("call", 1), ("call", 2), ("call", 3), ("call", 4)]
    # The rest follows when the hello comes.
    hello(engine)
    wait_until(lambda: len(order(engine)) == 6, what="the observe")
    assert order(engine)[4:] == [("register", CB), ("observe", "o1")]


def test_more_calls_than_the_queue_holds_wait_for_the_hello(
    engine_factory: Any, connect: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr("iii.iii.MAX_QUEUE_SIZE", 3)
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    calls = [start(client, n) for n in range(10)]
    hello(engine)
    assert [call.result(5) for call in calls] == list(range(10))


def test_a_shutdown_before_the_hello_sends_the_void_calls(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    client = connect(engine, wait_registered=False)
    client.call({"function_id": OTHER, "payload": 1, **VOID})
    settle(client, engine)
    assert order(engine) == []
    client.shutdown()
    wait_until(lambda: order(engine) == [("call", 1)], what="the void call")


def test_a_shutdown_before_the_hello_ends_the_waiting_calls(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    client = connect(engine, wait_registered=False)
    call = start(client, 1)
    begun = time.monotonic()
    client.shutdown()
    with pytest.raises(InvocationError) as raised:
        call.result(1)
    assert raised.value.code == "SHUTDOWN"
    assert time.monotonic() - begun < 5


def test_a_call_of_a_handler_and_of_a_hook_at_the_start(engine_factory: Any, connect: Any) -> None:
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    hooked: list[Any] = []

    async def handler(payload: Any) -> Any:
        return await client.call_async({"function_id": OTHER, "payload": payload, "timeout_ms": 5000})

    async def added(_: Any) -> None:
        hooked.append(await client.call_async({"function_id": OTHER, "payload": "hook", "timeout_ms": 5000}))

    client.on_observer_added(CB, added)
    client.register_function(CB, handler)
    loop_barrier(client)
    engine.deliver(invoke(CB, "early", "i1"))
    loop_barrier(client)
    hello(engine, ["observe.v1", "observe.v2"])
    engine.deliver({
        "type": "functionregistered", "id": CB, "namespace": "default", "revision": 0,
        "local_dispatch": True, "observers": [],
    })
    engine.deliver(observer_added(CB, 1, {"id": "o", "args": {}, "filters": {}, "target": "t::a", "capture": []}))
    engine.deliver(invoke(CB, "late", "i2"))
    wait_until(lambda: answers(engine, "i1") and answers(engine, "i2") and hooked, what="the calls")
    assert [answers(engine, i)[0]["result"] for i in ("i1", "i2")] == ["early", "late"]
    assert order(engine)[0] == ("register", CB)
