"""Python input-policy wire tests using only ephemeral fake engines."""

from __future__ import annotations

import asyncio
import io
import json
import threading
from collections import UserDict
from collections.abc import Callable
from types import MappingProxyType
from typing import Any

import pytest
from observe_fake_engine import FakeEngine, answers, function_registered, invoke, rejected, settle, wait_until
from pydantic import BaseModel, Field, TypeAdapter, ValidationError

import iii._fn as fn_module
import iii.invocation_context as invocation_context
from iii import InvocationError, OutputStream, PayloadFunctionRef, fn
from iii._channels import ChannelReader, ChannelWriter
from iii._interface import INTERFACE_ENV
from iii.function_ref import FunctionRef
from iii.iii import III
from iii.iii_types import HttpInvocationConfig, RegisterFunctionMessage, StreamChannelRef

POLICY = "fx.function-policy.v1"
OBSERVE = "observe.v1"
PUBLICATION = "fx.publication.v1"
POLICY_FEATURES = [OBSERVE, POLICY, PUBLICATION]
CONTEXT = "fx.context.v1"
SCALAR = {"type": "string", "x-iii-function-ref": True}
#: A marked schema: its definition waits for the engine's policy support.
POLICY_SCHEMA = {"request_format": SCALAR}


class Callback(BaseModel):
    on_done: PayloadFunctionRef[int, str] = Field(alias="onDone")


class Request(BaseModel):
    nested: Callback
    optional: PayloadFunctionRef[int, str] | None = None
    plain: str = "literal"


@pytest.fixture(autouse=True)
def isolated_definitions(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(fn_module, "_DEFINITIONS", [])
    monkeypatch.setattr(invocation_context, "_CLIENTS", [])
    monkeypatch.setenv(INTERFACE_ENV, "")
    monkeypatch.delenv("III_FX", raising=False)


def registrations(engine: FakeEngine) -> dict[str, dict[str, Any]]:
    return {frame["id"]: frame for frame in engine.frames_of("registerfunction", -1)}


def accepted(engine, target, **fields):
    return dict(function_registered(target, **fields), publication_id=registrations(engine)[target]["publication_id"])


def test_payload_reference_is_a_pydantic_string_and_not_a_lifecycle_handle() -> None:
    adapter = TypeAdapter(PayloadFunctionRef[int, str])
    assert adapter.json_schema() == SCALAR
    assert adapter.json_schema(mode="serialization") == SCALAR
    ref = adapter.validate_json('"orders::callback"')
    assert ref.id == ref == "orders::callback"
    assert not isinstance(ref, FunctionRef)
    assert adapter.dump_json(ref) == b'"orders::callback"'
    request = Request.model_validate({"nested": {"onDone": ref}})
    assert isinstance(request.nested.on_done, PayloadFunctionRef)
    assert request.model_dump(by_alias=True, exclude_none=True)["nested"] == {"onDone": "orders::callback"}
    schema = Request.model_json_schema()
    assert schema["properties"]["nested"] == {"$ref": "#/$defs/Callback"}
    assert schema["$defs"]["Callback"]["properties"]["onDone"]["x-iii-function-ref"] is True
    assert "x-iii-function-ref" not in schema["properties"]["plain"]
    for malformed in (False, 10, b"orders::callback", None, {"id": ref}, " "):
        with pytest.raises(ValidationError):
            adapter.validate_python(malformed)
    with pytest.raises(RuntimeError, match="no iii client"):
        ref.call(1)


def test_a_registration_message_refuses_bound_in_each_kind_of_mapping() -> None:
    message = {"id": "orders::limited", "bound": "read-only"}
    for data in (message, UserDict(message), MappingProxyType(message)):
        with pytest.raises(ValueError, match="bound"):
            RegisterFunctionMessage.model_validate(data)
    assert RegisterFunctionMessage.model_validate(UserDict({"id": "orders::open"})).id == "orders::open"


def test_the_removed_bound_option_is_refused_and_never_dropped(engine_factory, connect) -> None:
    engine = engine_factory(POLICY_FEATURES)
    client = connect(engine)
    target = "orders::limited"
    limit: dict[str, Any] = {"bound": "read-only"}
    with pytest.raises(TypeError, match="bound"):
        client.register_function(target, lambda value: value, **limit)
    with pytest.raises(TypeError, match="bound"):
        fn(lambda data: data, function_id=target, **limit)
    with pytest.raises(TypeError, match="bound"):
        fn(function_id=target, **limit)
    with pytest.raises(ValidationError, match="worker-compose"):
        RegisterFunctionMessage.model_validate({"id": target, **limit})
    with pytest.raises(ValidationError, match="worker-compose"):
        RegisterFunctionMessage(id=target, **limit)
    settle(client, engine)
    assert not registrations(engine) and not fn_module._DEFINITIONS


@pytest.mark.parametrize("branches", [list, tuple], ids=["list", "tuple"])
def test_nullable_ref_uses_wire_schema_for_negotiation(engine_factory, connect, branches) -> None:
    engine = engine_factory("silent")
    client = connect(engine, wait_registered=False)
    target = "orders::nullable-ref"
    variants = [SCALAR, {"type": "null"}]
    client.register_function(target, lambda value: value, request_format={"anyOf": branches(variants)})
    settle(client, engine)
    assert target not in registrations(engine)
    engine.deliver({"type": "workerregistered", "worker_id": "test", "features": POLICY_FEATURES})
    settle(client, engine)
    frame = registrations(engine)[target]
    assert frame["request_format"] == {"anyOf": variants}
    assert frame["publication_id"]


def test_policy_held_until_each_socket_ack_and_replayed_from_snapshot(
    engine_factory: Callable[..., FakeEngine], connect: Callable[..., III], caplog: pytest.LogCaptureFixture
) -> None:
    engine = engine_factory("silent")
    schema = {"type": "string", "examples": [SCALAR], "allOf": [SCALAR]}

    @fn(function_id="orders::marked", request_format=schema)
    def marked(data: str) -> str:
        return data

    @fn(function_id="orders::callback")
    def callback(data: Request) -> str:
        return data.nested.on_done.id

    schema["allOf"] = []
    client = connect(engine, wait_registered=False)

    @fn(function_id="orders::override", request_format={"type": "string", "examples": [SCALAR]})
    def override(data: Request) -> str:
        return data.nested.on_done.id

    settle(client, engine)
    # Nothing is registered before the engine's hello, ordinary functions included.
    assert registrations(engine) == {}

    def ack(features: list[str]) -> None:
        engine.deliver({"type": "workerregistered", "worker_id": "test", "features": features})
        settle(client, engine)

    ack([CONTEXT, *POLICY_FEATURES])
    # One frame per function, each with its publication id.
    sent = [frame["id"] for frame in engine.frames_of("registerfunction", -1)]
    assert sorted(sent) == ["orders::callback", "orders::marked", "orders::override"]
    first = registrations(engine)
    assert all(frame["publication_id"] for frame in first.values())
    assert first["orders::override"]["request_format"] == {"type": "string", "examples": [SCALAR]}
    assert first["orders::marked"]["request_format"] == {"type": "string", "examples": [SCALAR], "allOf": [SCALAR]}
    assert first["orders::callback"]["request_format"] == {
        "$schema": "https://json-schema.org/draft/2020-12/schema", **Request.model_json_schema(),
    }

    engine.drop()
    wait_until(lambda: len(engine.sockets) == 2 and not client._registered_on_connection)
    settle(client, engine)
    assert registrations(engine) == {}
    ack([CONTEXT])
    # An engine without fx.publication.v1 gets the ordinary function once, without an id.
    assert [frame["id"] for frame in engine.frames_of("registerfunction", -1)] == ["orders::override"]
    assert "publication_id" not in registrations(engine)["orders::override"]
    assert POLICY in caplog.text and "stays unregistered" in caplog.text

    late = client.register_function("orders::named", lambda value: value, **POLICY_SCHEMA)
    assert isinstance(late, FunctionRef) and late.id == "orders::named"
    settle(client, engine)
    assert "orders::named" not in registrations(engine)

    engine.features = [CONTEXT, *POLICY_FEATURES]
    engine.drop()
    wait_until(lambda: len(engine.sockets) == 3 and client._registered_on_connection)
    settle(client, engine)
    replayed = registrations(engine)
    for name, frame in first.items():
        assert replayed[name]["publication_id"] != frame["publication_id"]
        assert {**replayed[name], "publication_id": frame["publication_id"]} == frame
    assert replayed[late.id]["request_format"] == SCALAR
    late.unregister()
    settle(client, engine)
    assert engine.frames_of("unregisterfunction", -1) == [{"type": "unregisterfunction", "id": late.id}]


def test_reference_calls_use_the_active_client_and_invocation_correlation(
    engine_factory: Callable[..., FakeEngine], connect: Callable[..., III], monkeypatch: pytest.MonkeyPatch,
) -> None:
    other = engine_factory([CONTEXT, POLICY])
    engine = engine_factory([CONTEXT, *POLICY_FEATURES, "local-dispatch.v1"])
    monkeypatch.delenv("III_NAMESPACE", raising=False)
    other_client = connect(other)
    client = connect(engine, namespace="scoped")
    # The already-connected client announced the default namespace.
    monkeypatch.setenv("III_NAMESPACE", "next-connection")

    @fn(function_id="orders::async")
    async def relay(data: Request) -> str:
        return await data.nested.on_done.call_async(12, timeout_ms=1_000, metadata={"sidecar": True})

    @fn(function_id="orders::sync")
    def relay_sync(ref: PayloadFunctionRef[int, str]) -> str:
        return ref.call(8)

    def answer(frame: dict[str, Any]) -> list[dict[str, Any]]:
        if frame.get("function_id") not in {"configuration::custom", "engine::queue::list_topics"}:
            return []
        return [{"type": "invocationresult", "invocation_id": frame["invocation_id"], "result": str(frame["data"])}]

    client.register_function("configuration::custom", lambda value: "wrong local handler")
    engine.on_frame = other.on_frame = answer
    settle(client, engine)
    engine.deliver(accepted(engine, "configuration::custom", local_dispatch=True, namespace="scoped"))
    engine.deliver(accepted(engine, "orders::async", local_dispatch=True, namespace="scoped"))
    settle(client, engine)
    assert client._functions["configuration::custom"].observe.local_dispatch
    assert not client._functions["orders::async"].observe.local_dispatch
    config_ref = PayloadFunctionRef[int, str]("configuration::custom")
    engine_ref = PayloadFunctionRef[int, str]("engine::queue::list_topics")
    assert config_ref.call(3, client=other_client) == "3"
    assert asyncio.run(engine_ref.call_async(4, client=other_client)) == "4"
    for mode, ref, value in (("async", engine_ref, 12), ("sync", config_ref, 8)):
        payload = {"nested": {"onDone": ref}} if mode == "async" else ref
        name = f"orders::{mode}"
        engine.deliver(accepted(engine, name, namespace="scoped"))
        engine.deliver(invoke(name, payload, mode, fx_context=f"scope-{mode}",
                              publication_id=registrations(engine)[name]["publication_id"]))
        [reply] = engine.wait_for(lambda: answers(engine, mode))
        assert reply["result"] == str(value)
        child = next(frame for frame in engine.frames_of("invokefunction") if frame.get("data") == value)
        assert child["function_id"] == ref.id
        assert child["namespace"] == "scoped"
        assert child["fx_context"] == f"scope-{mode}"
        assert child["caller"]["invocation_id"] == mode
        assert child["invocation_id"] != mode
        assert child.get("metadata") == ({"sidecar": True} if mode == "async" else None)
    explicit = {frame["function_id"]: frame["namespace"] for frame in other.frames_of("invokefunction")
                if frame.get("function_id") in {config_ref.id, engine_ref.id}}
    assert explicit == {config_ref.id: "default", engine_ref.id: "default"}


def test_owned_policy_call_waits_for_registration_on_each_socket(
    engine_factory: Callable[..., FakeEngine], connect: Callable[..., III]
) -> None:
    engine = engine_factory("silent")
    client = connect(engine, wait_registered=False, namespace="scoped")
    target = "orders::marked"
    client.register_function(target, lambda value: value, **POLICY_SCHEMA)

    def answer(frame: dict[str, Any]) -> list[dict[str, Any]]:
        if frame.get("type") != "invokefunction" or frame.get("function_id") != target:
            return []
        if frame.get("namespace") == "elsewhere" or target in registrations(engine):
            return [{"type": "invocationresult", "invocation_id": frame["invocation_id"], "result": frame["data"]}]
        return [{"type": "invocationresult", "invocation_id": frame["invocation_id"],
                 "error": {"code": "function_not_found", "message": "Registration not received"}}]

    engine.on_frame = answer
    for value in (1, 2):
        call = asyncio.run_coroutine_threadsafe(
            client.call_async({"function_id": target, "payload": value}), client._loop,
        )
        assert client.call({"function_id": target, "namespace": "elsewhere", "payload": 3}) == 3
        with pytest.raises(InvocationError) as exc:
            client.call({"function_id": target, "payload": 4, "timeout_ms": 30})
        assert exc.value.code == "TIMEOUT"
        settle(client, engine)
        assert target not in registrations(engine) and not call.done()
        engine.deliver({"type": "workerregistered", "worker_id": "test", "features": POLICY_FEATURES})
        settle(client, engine)
        assert target in registrations(engine) and not call.done()
        if value == 2:
            # Simulate the previous receive loop yielding a buffered frame after
            # this connection already owns the SDK (the old wire is closed).
            async def deliver_from_old_socket() -> None:
                current = client._ws

                class OldSocket:
                    async def __aiter__(self):
                        client._ws = current
                        yield json.dumps(accepted(engine, target, namespace="scoped"))

                client._ws = OldSocket()
                await client._receive_loop()

            client._run_on_loop(deliver_from_old_socket())
        engine.deliver(accepted(engine, target, namespace="elsewhere"))
        settle(client, engine)
        assert not call.done()
        assert not any(frame.get("namespace") == "scoped" for frame in calls_to(engine, target, -1))
        engine.deliver(accepted(engine, target, namespace="scoped"))
        assert call.result(5) == value
        frames = [(f["type"], f.get("id"), f.get("data")) for f in engine.frames(-1)
                  if f.get("id") == target or (f.get("function_id") == target and f.get("namespace") == "scoped")]
        assert frames == [("registerfunction", target, None), ("invokefunction", None, value)]
        if value == 1:
            engine.drop()
            wait_until(lambda: len(engine.sockets) == 2 and not client._registered_on_connection)


@pytest.mark.parametrize(
    "options",
    [
        {"request_format": SCALAR},
        {"request_format": {"anyOf": [SCALAR, {"type": "number"}]}},
    ],
)
def test_engine_policy_refusal_does_not_disconnect_worker(
    engine_factory: Callable[..., FakeEngine], connect: Callable[..., III],
    caplog: pytest.LogCaptureFixture, options: dict[str, Any],
) -> None:
    engine = engine_factory(POLICY_FEATURES)
    client = connect(engine)
    target = "orders::invalid"
    client.register_function(target, lambda value: value, **options)
    call = start_call(client, target)
    settle(client, engine)
    assert not call.done()
    engine.deliver(dict(rejected(target, code="INVALID_FUNCTION_POLICY"),
                        publication_id=registrations(engine)[target]["publication_id"]))
    with pytest.raises(InvocationError) as exc:
        call.result(5)
    assert exc.value.code == "INVALID_FUNCTION_POLICY"
    engine.deliver(accepted(engine, target))
    settle(client, engine)
    assert not calls_to(engine, target)
    assert client._pending == {}
    assert "INVALID_FUNCTION_POLICY" in caplog.text
    assert client._functions["orders::invalid"].observe.released_epoch == client._connection_epoch
    ordinary = client.register_function("orders::plain", lambda value: value)
    settle(client, engine)
    assert set(registrations(engine)) == {"orders::invalid", ordinary.id}
    engine.deliver(invoke(ordinary.id, "still serving", "plain"))
    [reply] = engine.wait_for(lambda: answers(engine, "plain"))
    assert reply["result"] == "still serving"


def calls_to(engine: FakeEngine, target: str, connection: int | None = None) -> list[dict[str, Any]]:
    return [frame for frame in engine.frames_of("invokefunction", connection) if frame.get("function_id") == target]


def start_call(client: III, target: str, **request: Any):
    return asyncio.run_coroutine_threadsafe(
        client.call_async({"function_id": target, "payload": 1, "timeout_ms": 3000, **request}), client._loop,
    )


def echo(frame: dict[str, Any]) -> list[dict[str, Any]]:
    if frame.get("type") == "invokefunction" and "invocation_id" in frame:
        return [{"type": "invocationresult", "invocation_id": frame["invocation_id"], "result": frame["data"]}]
    return []


def test_policy_requires_observe_v1_but_plain_void_does_not(engine_factory, connect) -> None:
    engine = engine_factory([POLICY])
    client = connect(engine)
    client.register_function("orders::plain", lambda value: value)
    client.register_function("orders::marked", lambda value: value, **POLICY_SCHEMA)
    with pytest.raises(InvocationError) as exc:
        client.call({"function_id": "orders::marked", "payload": None, "action": {"type": "void"}})
    assert exc.value.code == "UNSUPPORTED"
    assert client.call({"function_id": "orders::plain", "payload": None, "action": {"type": "void"}}) is None
    settle(client, engine)
    assert set(registrations(engine)) == {"orders::plain"}
    assert not calls_to(engine, "orders::marked")
    [plain] = calls_to(engine, "orders::plain")
    assert "invocation_id" not in plain


def test_withdrawn_ack_cannot_accept_replacement_on_same_socket(engine_factory, connect) -> None:
    engine = engine_factory(POLICY_FEATURES)
    engine.on_frame = echo
    client = connect(engine)
    target = "orders::swap"
    first = client.register_function(target, lambda value: value, **POLICY_SCHEMA, description="old")
    old_call = start_call(client, target)
    settle(client, engine)
    assert not old_call.done()
    old_ack = accepted(engine, target)
    first.unregister()
    client.register_function(target, lambda value: value, **POLICY_SCHEMA, description="new")
    new_call = start_call(client, target, action={"type": "void"})
    with pytest.raises(InvocationError) as exc:
        old_call.result(5)
    assert exc.value.code == "function_not_found"
    settle(client, engine)
    engine.deliver(old_ack)
    settle(client, engine)
    assert registrations(engine)[target]["description"] == "new"
    assert not calls_to(engine, target) and not new_call.done()
    engine.deliver(accepted(engine, target))
    assert new_call.result(5) is None
    settle(client, engine)
    [frame] = calls_to(engine, target)
    assert frame["action"] == {"type": "void"} and "invocation_id" not in frame


@pytest.mark.parametrize("ambiguous", ["overlap", "external-http"])
def test_ambiguous_registration_does_not_release_policy_or_block_unrelated_calls(engine_factory, connect, ambiguous):
    engine = engine_factory(POLICY_FEATURES)
    engine.on_frame = echo
    client = connect(engine)
    target = "orders::ambiguous"
    if ambiguous == "external-http":
        with pytest.warns(FutureWarning):
            ref = client.register_function(target, HttpInvocationConfig(url="https://example.invalid/external"))
    else:
        ref = client.register_function(target, lambda value: value)
    settle(client, engine)
    retired = accepted(engine, target)
    ref.unregister()
    if ambiguous == "overlap":
        ref = client.register_function(target, lambda value: value)
        settle(client, engine)
        ref.unregister()
    client.register_function(target, lambda value: value, **POLICY_SCHEMA)
    call = start_call(client, target)
    engine.deliver(retired)
    engine.deliver(function_registered(target))
    settle(client, engine)
    assert registrations(engine)[target]["request_format"] == SCALAR
    assert not calls_to(engine, target) and not call.done()
    assert client.call({"function_id": "orders::remote", "payload": 4}) == 4
    engine.deliver(accepted(engine, target))
    assert call.result(5) == 1
    assert len(engine.sockets) == 1
    assert len(client._publications) == 1


def test_replacement_during_pipe_allocation_cancels_original_call(engine_factory, connect, monkeypatch) -> None:
    engine = engine_factory(POLICY_FEATURES)
    engine.on_frame = echo
    client = connect(engine)
    target = "orders::streams"
    old = client.register_function(target, lambda value: value, **POLICY_SCHEMA, description="old")
    settle(client, engine)
    engine.deliver(accepted(engine, target))
    settle(client, engine)
    creating = threading.Event()
    resume = asyncio.Event()
    released = threading.Event()

    async def create_pipe(**_):
        creating.set()
        await resume.wait()
        return (
            StreamChannelRef(channel_id="mock", access_key="writer", direction="write"),
            StreamChannelRef(channel_id="mock", access_key="reader", direction="read"),
        )

    async def close(_reader, *, open_first: bool = False):
        assert open_first
        released.set()

    monkeypatch.setattr(client, "_create_pipe", create_pipe)
    monkeypatch.setattr(ChannelReader, "close", close)
    sink = OutputStream.to(io.BytesIO())
    call = start_call(client, target, payload=sink)
    assert creating.wait(5)
    old.unregister()
    client.register_function(target, lambda value: value, **POLICY_SCHEMA, description="new")
    settle(client, engine)
    engine.deliver(accepted(engine, target))
    settle(client, engine)
    client._loop.call_soon_threadsafe(resume.set)
    with pytest.raises(InvocationError) as exc:
        call.result(5)
    assert exc.value.code == "function_not_found"
    assert released.wait(5) and sink._aborted is not None
    assert not calls_to(engine, target)
    assert client._pending == {}


def test_policy_deadline_cleans_up_partial_pipe_allocation(engine_factory, connect, monkeypatch) -> None:
    engine = engine_factory(POLICY_FEATURES)
    client = connect(engine)
    target = "orders::pipe-timeout"
    client.register_function(target, lambda value: value, **POLICY_SCHEMA)
    settle(client, engine)
    engine.deliver(accepted(engine, target))
    released = threading.Event()
    requests = 0

    async def create_pipe(**_):
        nonlocal requests
        requests += 1
        if requests == 2:
            await asyncio.Future()
        return (
            StreamChannelRef(channel_id="partial", access_key="writer", direction="write"),
            StreamChannelRef(channel_id="partial", access_key="reader", direction="read"),
        )

    async def abort(_writer, _reason: str):
        released.set()

    monkeypatch.setattr(client, "_create_pipe", create_pipe)
    monkeypatch.setattr(ChannelWriter, "abort", abort)
    sinks = [OutputStream.to(io.BytesIO()), OutputStream.to(io.BytesIO())]
    with pytest.raises(InvocationError) as exc:
        client.call({"function_id": target, "payload": sinks, "timeout_ms": 100})
    assert exc.value.code == "TIMEOUT"
    assert released.wait(5)
    assert not any(sink._transferred for sink in sinks)
    assert not calls_to(engine, target)
    assert client._pending == {}
