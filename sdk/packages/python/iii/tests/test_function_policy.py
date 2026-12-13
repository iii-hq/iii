"""Python input-policy wire tests using only ephemeral fake engines."""

from __future__ import annotations

import asyncio
from collections.abc import Callable
from typing import Any

import pytest
from observe_fake_engine import FakeEngine, answers, function_registered, invoke, rejected, settle, wait_until
from pydantic import BaseModel, Field, TypeAdapter, ValidationError

import iii._fn as fn_module
import iii.invocation_context as invocation_context
from iii import FxInlineBound, InvocationError, PayloadFunctionRef, fn
from iii._interface import INTERFACE_ENV
from iii.function_ref import FunctionRef
from iii.iii import III
from iii.iii_types import RegisterFunctionMessage

POLICY = "fx.function-policy.v1"
CONTEXT = "fx.context.v1"
SCALAR = {"type": "string", "x-iii-function-ref": True}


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


@pytest.mark.parametrize(
    "bound",
    [None, 4, "", "INVALID", {}, {"effects": {}}, {"grade": "declared"},
     {"grade": "unknown", "effects": {}}, {"grade": "declared", "effects": {}, "name": "inline"},
     {"grade": "declared", "effects": {"io": False}}, {"grade": "declared", "effects": {}, "unknown": None}],
)
def test_bad_wire_bound_is_not_coerced_to_an_unbounded_registration(bound: Any) -> None:
    with pytest.raises(ValidationError, match="bound"):
        RegisterFunctionMessage.model_validate({"id": "orders::bad", "bound": bound})
    with pytest.raises(ValidationError, match="bound"):
        fn(lambda data: data, function_id="orders::bad", bound=bound)
    assert not fn_module._DEFINITIONS
    assert "bound" not in RegisterFunctionMessage(id="plain").model_dump(by_alias=True, exclude_none=True)


def test_policy_held_until_each_socket_ack_and_replayed_from_snapshot(
    engine_factory: Callable[..., FakeEngine], connect: Callable[..., III], caplog: pytest.LogCaptureFixture
) -> None:
    engine = engine_factory("silent")
    bound: FxInlineBound = {"grade": "confirmed", "effects": {"read": ["orders"]}, "unknown": []}

    @fn(function_id="orders::bounded", bound=bound)
    def bounded(data: str) -> str:
        return data

    @fn(function_id="orders::callback")
    def callback(data: Request) -> str:
        return data.nested.on_done.id

    bound["effects"]["read"] = "all"
    client = connect(engine, wait_registered=False)

    @fn(function_id="orders::override", request_format={"type": "string", "examples": [SCALAR]})
    def override(data: Request) -> str:
        return data.nested.on_done.id

    settle(client, engine)
    assert set(registrations(engine)) == {"orders::override"}
    assert registrations(engine)["orders::override"]["request_format"] == {"type": "string", "examples": [SCALAR]}
    assert "bound" not in registrations(engine)["orders::override"]

    def ack(features: list[str]) -> None:
        engine.deliver({"type": "workerregistered", "worker_id": "test", "features": features})
        settle(client, engine)

    ack([CONTEXT, POLICY])
    first = registrations(engine)
    assert first["orders::bounded"]["bound"] == {
        "grade": "confirmed", "effects": {"read": ["orders"]}, "unknown": [],
    }
    assert first["orders::callback"]["request_format"] == {
        "$schema": "https://json-schema.org/draft/2020-12/schema", **Request.model_json_schema(),
    }
    assert "bound" not in first["orders::callback"]

    engine.drop()
    wait_until(lambda: len(engine.sockets) == 2 and not client._registered_on_connection)
    settle(client, engine)
    assert set(registrations(engine)) == {"orders::override"}
    ack([CONTEXT])
    assert set(registrations(engine)) == {"orders::override"}
    assert POLICY in caplog.text and "stays unregistered" in caplog.text

    late = client.register_function("orders::named", lambda value: value, bound="read-only")
    assert isinstance(late, FunctionRef) and late.id == "orders::named"
    settle(client, engine)
    assert "orders::named" not in registrations(engine)

    engine.features = [POLICY, CONTEXT]
    engine.drop()
    wait_until(lambda: len(engine.sockets) == 3 and client._registered_on_connection)
    settle(client, engine)
    assert registrations(engine) == {
        **first, late.id: {"type": "registerfunction", "id": late.id, "bound": "read-only"},
    }
    late.unregister()
    settle(client, engine)
    assert engine.frames_of("unregisterfunction", -1) == [{"type": "unregisterfunction", "id": late.id}]


def test_reference_calls_use_the_active_client_and_invocation_correlation(
    engine_factory: Callable[..., FakeEngine], connect: Callable[..., III], monkeypatch: pytest.MonkeyPatch,
) -> None:
    other = engine_factory([CONTEXT, POLICY])
    engine = engine_factory([CONTEXT, POLICY, "observe.v1", "local-dispatch.v1"])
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
    engine.deliver(function_registered("configuration::custom", local_dispatch=True, namespace="scoped"))
    engine.deliver(function_registered("orders::async", local_dispatch=True, namespace="scoped"))
    settle(client, engine)
    assert client._functions["configuration::custom"].observe.local_dispatch
    assert not client._functions["orders::async"].observe.local_dispatch
    config_ref = PayloadFunctionRef[int, str]("configuration::custom")
    engine_ref = PayloadFunctionRef[int, str]("engine::queue::list_topics")
    assert config_ref.call(3, client=other_client) == "3"
    assert asyncio.run(engine_ref.call_async(4, client=other_client)) == "4"
    for mode, ref, value in (("async", engine_ref, 12), ("sync", config_ref, 8)):
        payload = {"nested": {"onDone": ref}} if mode == "async" else ref
        engine.deliver(invoke(f"orders::{mode}", payload, mode, fx_context=f"scope-{mode}"))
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
    target = "orders::bounded"
    client.register_function(target, lambda value: value, bound="read-only")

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
        engine.deliver({"type": "workerregistered", "worker_id": "test", "features": [POLICY]})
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
        {"bound": "unassigned-tier"},
        {"request_format": {"anyOf": [SCALAR, {"type": "number"}]}},
    ],
)
def test_engine_policy_refusal_does_not_disconnect_worker(
    engine_factory: Callable[..., FakeEngine], connect: Callable[..., III],
    caplog: pytest.LogCaptureFixture, options: dict[str, Any],
) -> None:
    engine = engine_factory([POLICY])
    client = connect(engine)
    engine.on_frame = lambda frame: (
        [rejected("orders::invalid", code="INVALID_FUNCTION_POLICY")]
        if frame.get("id") == "orders::invalid" else []
    )
    client.register_function("orders::invalid", lambda value: value, **options)
    settle(client, engine)
    assert "INVALID_FUNCTION_POLICY" in caplog.text
    assert client._functions["orders::invalid"].observe.released_epoch == client._connection_epoch
    ordinary = client.register_function("orders::plain", lambda value: value)
    settle(client, engine)
    assert set(registrations(engine)) == {"orders::invalid", ordinary.id}
    engine.deliver(invoke(ordinary.id, "still serving", "plain"))
    [reply] = engine.wait_for(lambda: answers(engine, "plain"))
    assert reply["result"] == "still serving"
