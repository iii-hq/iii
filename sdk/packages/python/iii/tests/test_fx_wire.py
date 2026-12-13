"""Invocation failure transport and characterization of current caller frames."""

import asyncio
import contextvars
import json
import threading
from pathlib import Path

import pytest
from observe_fake_engine import answers, invoke

from iii import CallAction, InvocationError

CASES = json.loads((Path(__file__).resolve().parents[4] / "fixtures/fx/error-details-cases.json").read_text())["cases"]


@pytest.mark.parametrize("case", CASES, ids=lambda case: case["name"])
def test_remote_rejection_and_forwarding(engine, connect, case):
    client = connect(engine)
    body = case["error"]

    def answer(frame):
        if frame.get("function_id") == "remote::fail":
            return [{"type": "invocationresult", "function_id": frame["function_id"],
                     "invocation_id": frame["invocation_id"], "error": body}]

    engine.on_frame = answer
    with pytest.raises(InvocationError) as rejected:
        client.call({"function_id": "remote::fail", "payload": {}})
    error = rejected.value
    assert error.function_id == "remote::fail"
    assert error.invocation_id == engine.frames_of("invokefunction")[-1]["invocation_id"]
    assert (error.code, error.message) == (body["code"], body["message"])
    assert error.details == body.get("details")
    assert error.stacktrace == body.get("stacktrace")

    def relay(_):
        raise error

    client.register_function("relay::call", relay)
    engine.deliver(invoke("relay::call", {}, "executor"))
    [reply] = engine.wait_for(lambda: answers(engine, "executor"))
    assert reply["error"] == body


def test_overlapping_handlers_and_inherited_contexts(engine, connect):
    client = connect(engine)
    rendezvous = threading.Barrier(2, timeout=4)
    release = asyncio.Event()
    copied = []
    tasks = []

    def request(tag, void=False):
        req = {"function_id": "child::call", "payload": tag}
        if void:
            req["action"] = CallAction.Void()
        return req

    def answer(frame):
        if frame.get("function_id") == "child::call" and frame.get("invocation_id"):
            return [{"type": "invocationresult", "function_id": "child::call",
                     "invocation_id": frame["invocation_id"], "result": True}]

    engine.on_frame = answer

    async def late():
        await release.wait()
        await client.call_async(request("late-async", True))

    async def async_handler(data):
        tasks.append(asyncio.create_task(late()))
        await asyncio.to_thread(rendezvous.wait)
        return await client.call_async(request("async"))

    def sync_handler(data):
        rendezvous.wait()
        copied.append(contextvars.copy_context())
        client.call(request("sync-void", True))
        return client.call(request("sync"))

    for name, handler in [("async", async_handler), ("sync", sync_handler)]:
        fn = f"host::{name}"
        client.register_function(fn, handler)
        engine.deliver(invoke(fn, {}, f"executor-{name}", caller={"invocation_id": f"upstream-{name}"}))

    for name in ("async", "sync"):
        reply = engine.wait_for(lambda: answers(engine, f"executor-{name}"))[0]
        assert reply.get("result") is True, reply

    async def finish_task():
        release.set()
        await tasks[0]

    client._run_on_loop(finish_task())
    copied[0].run(client.call, request("late-sync", True))
    client.call(request("outside", True))
    def child_frames():
        return [f for f in engine.frames_of("invokefunction") if f.get("function_id") == "child::call"]

    engine.wait_for(lambda: len(child_frames()) == 6, what="all child calls including void sends")
    frames = child_frames()
    by_tag = {f["data"]: f for f in frames}
    assert "caller" not in by_tag["outside"]
    for name, tags in [("async", ["async", "late-async"]), ("sync", ["sync", "sync-void", "late-sync"])]:
        for tag in tags:
            frame = by_tag[tag]
            assert frame["caller"]["invocation_id"] == f"executor-{name}"
            assert frame["caller"]["parent"]["invocation_id"] == f"upstream-{name}"
            if tag == name:
                assert frame["invocation_id"] not in {f"executor-{name}", f"upstream-{name}"}
            else:
                assert "invocation_id" not in frame
    assert by_tag["async"]["invocation_id"] != by_tag["sync"]["invocation_id"]
