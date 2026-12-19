"""An ordinary function goes out once per connection, with its publication id.

The engine sends ``workerregistered`` first on every socket. A registration
sent before the SDK reads it had no ``publication_id``, so the SDK sent it a
second time with one: two ``registerfunction`` frames of one id on one socket
("already registered ... Overwriting" in the engine log).
"""

from __future__ import annotations

import asyncio
from typing import Any

import websockets
from iii_helpers.observability import ReconnectionConfig

from observe_fake_engine import FakeEngine, loop_barrier, settle, wait_until

PUB = "publication_id"
FEATURES = ["fx.publication.v1", "fx.function-policy.v1", "observe.v1", "observe.v2"]
NAME = "svc::plain"


def sent(engine: FakeEngine, connection: int) -> list[dict[str, Any]]:
    return [f for f in engine.frames_of("registerfunction", connection) if f["id"] == NAME]


def hello(engine: FakeEngine, features: list[str] | None) -> None:
    frame: dict[str, Any] = {"type": "workerregistered", "worker_id": "w", "reattach_token": "t"}
    if features is not None:
        frame["features"] = features
    engine.deliver(frame)


def test_registered_after_connect_before_hello(engine_factory, connect) -> None:
    # register_worker() returns when the socket is open; the worker registers
    # its functions before the SDK has read the engine's hello.
    engine = engine_factory("silent")
    client = connect(engine, wait_registered=False)
    client.register_function(NAME, lambda _: None)
    loop_barrier(client)
    hello(engine, FEATURES)
    wait_until(lambda: client._registered_on_connection, what="workerregistered")
    settle(client, engine)
    frames = sent(engine, 0)
    assert len(frames) == 1, frames
    assert frames[0][PUB]


def test_registered_before_connect(engine_factory, connect) -> None:
    # A function the worker registers before the socket opens (or an `@fn`
    # definition) is replayed by the connection setup.
    engine = engine_factory(FEATURES)
    client = connect(engine)
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    client.register_function(NAME, lambda _: None)
    wait_until(lambda: len(engine.sockets) == 2 and client._registered_on_connection, what="the reconnect")
    settle(client, engine)
    frames = sent(engine, 1)
    assert len(frames) == 1, frames
    assert frames[0][PUB]


def test_replay_after_reconnect(engine_factory, connect) -> None:
    engine = engine_factory(FEATURES)
    client = connect(engine)
    client.register_function(NAME, lambda _: None)
    settle(client, engine)
    assert len(sent(engine, 0)) == 1
    engine.drop()
    wait_until(lambda: len(engine.sockets) == 2 and client._registered_on_connection, what="the reconnect")
    settle(client, engine)
    frames = sent(engine, 1)
    assert len(frames) == 1, frames
    assert frames[0][PUB] and frames[0][PUB] != sent(engine, 0)[0][PUB]


def test_engine_without_publication_gets_one_frame_without_id(engine_factory, connect) -> None:
    # A pre-0.25 engine: its hello has no `features`.
    engine = engine_factory("legacy")
    client = connect(engine)
    client.register_function(NAME, lambda _: None)
    settle(client, engine)
    assert sent(engine, 0) == [{"type": "registerfunction", "id": NAME}]


def answer_calls(frame: dict[str, Any]) -> list[dict[str, Any]] | None:
    if frame.get("type") == "invokefunction" and frame.get("invocation_id"):
        return [{"type": "invocationresult", "invocation_id": frame["invocation_id"], "result": frame["function_id"]}]
    return None


def calls_to(engine: FakeEngine, function_id: str, connection: int) -> list[int]:
    frames = engine.frames(connection)
    return [
        i for i, f in enumerate(frames)
        if f.get("type") == "invokefunction" and f.get("function_id") == function_id
    ]


def test_own_call_before_hello_follows_the_registration(engine_factory, connect) -> None:
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(NAME, lambda _: None)
    own = asyncio.run_coroutine_threadsafe(
        client.call_async({"function_id": NAME, "payload": {}, "timeout_ms": 5000}), client._loop
    )
    # A call to a function of another worker does not wait for the hello.
    assert client.call({"function_id": "other::fn", "payload": {}, "timeout_ms": 5000}) == "other::fn"
    settle(client, engine)
    assert not calls_to(engine, NAME, 0) and not sent(engine, 0)
    hello(engine, FEATURES)
    assert own.result(5) == NAME
    frames = engine.frames(0)
    registered = frames.index(sent(engine, 0)[0])
    assert calls_to(engine, NAME, 0) and registered < calls_to(engine, NAME, 0)[0]


def test_call_queued_while_disconnected_follows_the_registration(engine_factory, connect) -> None:
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine)
    client.register_function(NAME, lambda _: None)
    settle(client, engine)
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    own = asyncio.run_coroutine_threadsafe(
        client.call_async({"function_id": NAME, "payload": {}, "timeout_ms": 5000}), client._loop
    )
    assert own.result(5) == NAME
    assert len(sent(engine, 1)) == 1
    registered = engine.frames(1).index(sent(engine, 1)[0])
    assert registered < calls_to(engine, NAME, 1)[0]


def test_call_ready_before_the_hello_step_follows_the_registration(engine_factory, connect) -> None:
    # The call's task is ready before the receive loop handles the hello and runs after it.
    engine = engine_factory("silent")
    client = connect(engine, wait_registered=False)
    client.register_function(NAME, lambda _: None)
    loop_barrier(client)

    async def race() -> None:
        call = asyncio.ensure_future(client._send({"type": "invokefunction", "function_id": NAME, "data": {}}))
        client._on_engine_features(FEATURES)
        await call

    client._run_on_loop(race())
    wait_until(lambda: calls_to(engine, NAME, 0), what="the call")
    registered = engine.frames(0).index(sent(engine, 0)[0])
    assert registered < calls_to(engine, NAME, 0)[0]


def test_call_from_the_loop_right_after_register_follows_the_registration(engine_factory, connect) -> None:
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine)
    late = "svc::late"

    async def register_and_call() -> Any:
        client.register_function(late, lambda _: None)
        return await client.call_async({"function_id": late, "payload": {}, "timeout_ms": 5000})

    assert client._run_on_loop(register_and_call()) == late
    frames = engine.frames(0)
    registered = [i for i, f in enumerate(frames) if f.get("type") == "registerfunction" and f.get("id") == late]
    assert registered and registered[0] < calls_to(engine, late, 0)[0]


def test_failed_connect_flush_keeps_the_frames_not_tried(engine_factory, connect) -> None:
    # The queued call to another worker fails on the dead socket; the own call after it is kept.
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine, reconnection_config=ReconnectionConfig(initial_delay_ms=1000, max_delay_ms=1000, jitter_factor=0.0))
    client.register_function(NAME, lambda _: None)
    settle(client, engine)
    real_send_json = client._send_json
    failed: list[str] = []

    async def fail_once(ws: Any, payload: str) -> None:
        if '"other::boom"' in payload and not failed:
            failed.append(payload)
            raise websockets.ConnectionClosed(None, None)
        await real_send_json(ws, payload)

    client._send_json = fail_once  # type: ignore[method-assign]
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    asyncio.run_coroutine_threadsafe(
        client.call_async({"function_id": "other::boom", "payload": {}, "timeout_ms": 5000}), client._loop
    )
    loop_barrier(client)
    own = asyncio.run_coroutine_threadsafe(
        client.call_async({"function_id": NAME, "payload": {}, "timeout_ms": 5000}), client._loop
    )
    loop_barrier(client)
    assert [f.get("function_id") for f in client._queue] == ["other::boom", NAME]
    assert own.result(5) == NAME
    assert failed


def test_refused_registration_is_not_sent_again_by_a_call(engine_factory, connect) -> None:
    # An engine without fx.publication.v1 refuses the function (another worker owns the id).
    engine = engine_factory(["observe.v1", "observe.v2"])

    def refuse(frame: dict[str, Any]) -> list[dict[str, Any]] | None:
        if frame.get("type") == "registerfunction" and frame.get("id") == NAME:
            return [{
                "type": "registrationrejected", "code": "FUNCTION_NAMESPACE_CONFLICT",
                "namespace": "default", "function_id": NAME, "owner_worker_id": "other",
            }]
        return answer_calls(frame)

    engine.on_frame = refuse
    client = connect(engine)
    client.register_function(NAME, lambda _: None)
    settle(client, engine)
    for _ in range(3):
        assert client.call({"function_id": NAME, "payload": {}, "timeout_ms": 5000}) == NAME
    settle(client, engine)
    assert len(sent(engine, 0)) == 1


def test_held_call_whose_caller_timed_out_is_not_written_late(engine_factory, connect) -> None:
    # The held call waits behind its registration's write (as behind a fragmented
    # message); the caller times out meanwhile.
    engine = engine_factory("silent")
    engine.on_frame = answer_calls
    client = connect(engine, wait_registered=False)
    client.register_function(NAME, lambda _: None)
    loop_barrier(client)
    real_send_json = client._send_json
    one_at_a_time = asyncio.Lock()
    release = asyncio.Event()

    async def slow_registration(ws: Any, payload: str) -> None:
        async with one_at_a_time:
            if '"registerfunction"' in payload:
                await release.wait()
            await real_send_json(ws, payload)

    client._send_json = slow_registration  # type: ignore[method-assign]
    own = asyncio.run_coroutine_threadsafe(
        client.call_async({"function_id": NAME, "payload": {}, "timeout_ms": 2000}), client._loop
    )
    loop_barrier(client)
    hello(engine, FEATURES)
    # The write was scheduled while the caller waited.
    wait_until(lambda: client._held_sends, what="the held write")
    try:
        own.result(5)
        raise AssertionError("the call did not time out")
    except Exception as error:  # noqa: BLE001
        assert getattr(error, "code", None) == "TIMEOUT", error
    client._loop.call_soon_threadsafe(release.set)
    wait_until(lambda: sent(engine, 0), what="the registration")
    settle(client, engine)
    assert not calls_to(engine, NAME, 0)



def test_write_cancelled_before_it_ran_frees_its_bytes(engine_factory, connect) -> None:
    # A caller that stops in the loop step that scheduled its held write
    # cancels the write before its task runs.
    engine = engine_factory(FEATURES)
    client = connect(engine)
    settle(client, engine)

    async def cancel_at_once() -> tuple[int, int]:
        before = client._inflight_bytes
        send = client._send_frame('{"type":"invokefunction","function_id":"svc::never","data":{}}')
        assert send is not None
        send.cancel()
        await asyncio.wait([send])
        return before, client._inflight_bytes

    before, after = client._run_on_loop(cancel_at_once())
    assert after == before
    settle(client, engine)
    assert not calls_to(engine, "svc::never", 0)


def test_queued_call_whose_caller_timed_out_is_not_replayed(engine_factory, connect) -> None:
    engine = engine_factory(FEATURES)
    engine.on_frame = answer_calls
    client = connect(engine, reconnection_config=ReconnectionConfig(initial_delay_ms=1000, max_delay_ms=1000, jitter_factor=0.0))
    settle(client, engine)
    engine.drop()
    wait_until(lambda: client._ws is None, what="the disconnect")
    late = asyncio.run_coroutine_threadsafe(
        client.call_async({"function_id": "other::late", "payload": {}, "timeout_ms": 200}), client._loop
    )
    try:
        late.result(5)
        raise AssertionError("the call did not time out")
    except Exception as error:  # noqa: BLE001
        assert getattr(error, "code", None) == "TIMEOUT", error
    assert [f.get("function_id") for f in client._queue] == ["other::late"]
    wait_until(lambda: len(engine.sockets) == 2 and client._registered_on_connection, what="the reconnect")
    assert client.call({"function_id": "other::barrier", "payload": {}, "timeout_ms": 5000}) == "other::barrier"
    assert not calls_to(engine, "other::late", 1)
