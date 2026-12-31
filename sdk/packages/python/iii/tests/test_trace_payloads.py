"""A function's ``trace_payloads`` keeps its calls' input and output off their
``execute`` spans: all of them (``False``), or those its predicate turns down
(a callable), for calls routed by the engine and local calls alike;
``trace_error_details=False`` keeps the error text of its failed calls off
them, and out of the log. Against a fake engine, with the spans in memory."""

from __future__ import annotations

import asyncio
import gc
import json
import logging
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest
from observe_fake_engine import (
    FakeEngine,
    answers,
    function_registered,
    invoke,
    observer_info,
    reported_items,
    settle,
    wait_until,
)
from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan, TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from pydantic import BaseModel

import iii._fn as fn_module
import iii.invocation_context as invocation_context
from iii import CallAction, InvocationError, ObserveRejection, fn
from iii._interface import INTERFACE_ENV
from iii.iii import III, _error_type, _records_payloads
from iii.iii_types import HttpInvocationConfig

#: A caller's trace that is not sampled (flags ``00``).
UNSAMPLED = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00"

Events = list[tuple[str | None, bool]]


@pytest.fixture
def spans(monkeypatch: pytest.MonkeyPatch) -> Iterator[InMemorySpanExporter]:
    monkeypatch.delenv("III_DISABLE_TRACE_PAYLOADS", raising=False)
    exporter = InMemorySpanExporter()
    provider = TracerProvider()
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    monkeypatch.setattr(trace, "get_tracer", lambda name, *args, **kwargs: provider.get_tracer(name))
    yield exporter
    provider.shutdown()


def payload_events(spans: InMemorySpanExporter, function_id: str) -> Events:
    """The payload events of each ``execute <function_id>`` span, in the order
    the spans ended: the recorded input's JSON, and whether an output was
    recorded."""
    events: Events = []
    for span in spans.get_finished_spans():
        if span.name != f"execute {function_id}":
            continue
        recorded = None
        for event in span.events:
            if event.name == "iii.invocation.input":
                recorded = str((event.attributes or {}).get("iii.payload.json", ""))
        output = any(event.name == "iii.invocation.output" for event in span.events)
        events.append((recorded, output))
    return events


def host(
    client: III,
    engine: FakeEngine,
    function_id: str,
    handler: Callable[..., Any],
    observers: list[dict[str, Any]] | None = None,
    **options: Any,
) -> None:
    """Registers ``function_id`` and has the engine confirm it, local dispatch on."""
    client.register_function(function_id, handler, **options)
    engine.deliver(function_registered(function_id, observers))
    state = client._functions[function_id].observe
    wait_until(lambda: state.local_dispatch, what=f"local dispatch of {function_id}")
    if observers:
        wait_until(lambda: len(state.active.observers) == len(observers), what="the observers")


def call_routed(engine: FakeEngine, function_id: str, data: Any, invocation_id: str, **fields: Any) -> dict[str, Any]:
    """Calls ``function_id`` through the engine and returns its answer."""
    engine.deliver(invoke(function_id, data, invocation_id, **fields))
    [answer] = engine.wait_for(lambda: answers(engine, invocation_id), what=f"the answer to {invocation_id}")
    return answer


def call_local(client: III, function_id: str, data: Any) -> Any:
    return client.call({"function_id": function_id, "payload": data})


def echo(data: Any) -> Any:
    return data


async def async_echo(data: Any) -> Any:
    return data


def counting(record: bool = True) -> tuple[Callable[[Any], bool], list[Any]]:
    """A predicate that answers ``record`` and keeps the inputs it was asked about."""
    asked: list[Any] = []

    def predicate(data: Any) -> bool:
        asked.append(data)
        return record

    return predicate, asked


def by_db(data: Any) -> bool:
    return isinstance(data, dict) and data.get("db") == "public"


def raises(data: Any) -> bool:
    raise RuntimeError("a predicate that raises")


# ── the decision ─────────────────────────────────────────────────────────


def test_a_function_records_the_payloads_its_predicate_admits() -> None:
    def records(rule: Callable[[Any], bool] | None, data: Any) -> bool:
        return _records_payloads(True, True, rule, data)

    private = {"db": "private"}
    assert records(None, private)
    assert not records(lambda _: False, private)
    assert not records(by_db, private)
    assert records(by_db, {"db": "public"})
    assert not records(raises, private)


def test_the_process_and_the_span_decide_before_the_function() -> None:
    data = {"db": "public"}
    assert not _records_payloads(True, False, None, data)
    assert not _records_payloads(False, True, None, data)
    predicate, asked = counting()
    assert not _records_payloads(True, False, predicate, data)
    assert not _records_payloads(False, True, predicate, data)
    assert asked == []
    assert _records_payloads(True, True, predicate, data)
    assert asked == [data]


# ── registration ─────────────────────────────────────────────────────────


def test_the_option_stays_on_the_worker(engine: FakeEngine, connect: Any) -> None:
    client = connect(engine)
    client.register_function("tp::off", echo, trace_payloads=False)
    client.register_function("tp::when", echo, trace_payloads=by_db)
    client.register_function("tp::default", echo)
    settle(client, engine)
    frames = [f for f in engine.frames_of("registerfunction") if str(f.get("id", "")).startswith("tp::")]
    assert {f["id"] for f in frames} == {"tp::off", "tp::when", "tp::default"}
    assert all("trace_payloads" not in frame for frame in frames), frames


def test_refuses_a_trace_payloads_that_is_neither_a_bool_nor_callable(engine: FakeEngine, connect: Any) -> None:
    client = connect(engine)
    with pytest.raises(TypeError, match="trace_payloads"):
        client.register_function("tp::bad", echo, trace_payloads="no")
    assert "tp::bad" not in client._functions


def test_refuses_an_async_predicate(engine: FakeEngine, connect: Any) -> None:
    async def admits(data: Any) -> bool:
        return True

    client = connect(engine)
    with pytest.raises(TypeError, match="synchronous"):
        client.register_function("tp::async", echo, trace_payloads=admits)
    assert "tp::async" not in client._functions


def test_only_true_admits_a_call() -> None:
    class Unanswerable:
        def __bool__(self) -> bool:
            raise ValueError("no truth value")

    for answer in (1, "yes", [True], None, Unanswerable()):
        assert _records_payloads(True, True, lambda data, a=answer: a, {"db": "public"}) is False, answer
    assert _records_payloads(True, True, lambda data: True, {"db": "public"}) is True


def test_a_predicate_that_returns_an_awaitable_records_nothing() -> None:
    async def later() -> bool:
        return True

    asked: list[Any] = []

    def returns_a_coroutine(data: Any) -> Any:
        coroutine = later()
        asked.append(coroutine)
        return coroutine

    assert _records_payloads(True, True, returns_a_coroutine, {"db": "public"}) is False
    [coroutine] = asked
    assert coroutine.cr_frame is None, "the coroutine is closed, not left never awaited"


# ── on a recording span ──────────────────────────────────────────────────


def test_default_and_true_record_input_and_output_routed_and_local(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    host(client, engine, "tp::default", echo)
    host(client, engine, "tp::on", echo, trace_payloads=True)
    for function_id in ("tp::default", "tp::on"):
        assert call_routed(engine, function_id, {"db": "a"}, f"{function_id}-routed")["result"] == {"db": "a"}
        assert call_local(client, function_id, {"db": "a"}) == {"db": "a"}
        # a routed call that wants no answer
        engine.deliver(invoke(function_id, {"db": "a"}, None))
        wait_until(lambda: len(payload_events(spans, function_id)) == 3, what=f"the unanswered call of {function_id}")
        events = payload_events(spans, function_id)
        assert len(events) == 3, (function_id, events)
        assert all(recorded is not None and '"a"' in recorded and output for recorded, output in events), events


def test_false_records_neither_routed_nor_local(engine: FakeEngine, connect: Any, spans: InMemorySpanExporter) -> None:
    client = connect(engine)
    host(client, engine, "tp::off", echo, trace_payloads=False)
    host(client, engine, "tp::off-async", async_echo, trace_payloads=False)
    for function_id in ("tp::off", "tp::off-async"):
        assert call_routed(engine, function_id, {"db": "a"}, f"{function_id}-routed")["result"] == {"db": "a"}
        assert call_local(client, function_id, {"db": "b"}) == {"db": "b"}
        # a routed call that wants no answer
        engine.deliver(invoke(function_id, {"db": "c"}, None))
        wait_until(lambda: len(payload_events(spans, function_id)) == 3, what=f"the unanswered call of {function_id}")
        assert payload_events(spans, function_id) == [(None, False)] * 3


def test_false_on_an_observed_function_keeps_its_span_bare_and_the_observers_report_whole(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    observers = [observer_info("o", "t::o", capture=["input", "output"])]
    host(client, engine, "tp::observed", echo, observers)
    host(client, engine, "tp::observed-off", echo, observers, trace_payloads=False)
    host(client, engine, "tp::observed-when", echo, observers, trace_payloads=by_db)
    engine.clear()
    for function_id, db in [
        ("tp::observed", "d"),
        ("tp::observed-off", "d"),
        ("tp::observed-when", "public"),
        ("tp::observed-when", "private"),
    ]:
        assert call_local(client, function_id, {"db": db}) == {"db": db}
    # routed by the engine, through the delivery path of an observed function
    assert call_routed(engine, "tp::observed-off", {"db": "e"}, "observed-off-routed")["result"] == {"db": "e"}
    assert call_routed(engine, "tp::observed-when", {"db": "public"}, "observed-when-routed-1")["result"] == {
        "db": "public"
    }
    assert call_routed(engine, "tp::observed-when", {"db": "private"}, "observed-when-routed-2")["result"] == {
        "db": "private"
    }
    settle(client, engine)

    [default] = payload_events(spans, "tp::observed")
    assert default[0] is not None and default[1]
    assert payload_events(spans, "tp::observed-off") == [(None, False), (None, False)]
    when = payload_events(spans, "tp::observed-when")
    assert len(when) == 4
    assert [recorded is not None and "public" in recorded and output for recorded, output in when].count(True) == 2
    assert all((recorded is None) == (not output) for recorded, output in when), when
    # What an observer captures is not the function's to keep: its report
    # carries the input, `trace_payloads=False` or not.
    reported = [item for item in reported_items(engine) if item["function_id"] == "tp::observed-off"]
    assert reported and reported[0]["input"] == {"db": "d"}, reported
    # the predicate's local calls too, the one it turned down included
    when_reported = [item["input"] for item in reported_items(engine) if item["function_id"] == "tp::observed-when"]
    assert {"db": "private"} in when_reported and {"db": "public"} in when_reported, when_reported


def test_a_predicate_records_only_the_inputs_it_admits_routed_and_local(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    host(client, engine, "tp::when", echo, trace_payloads=by_db)
    call_routed(engine, "tp::when", {"db": "public"}, "when-1")
    call_routed(engine, "tp::when", {"db": "private"}, "when-2")
    assert call_local(client, "tp::when", {"db": "private"}) == {"db": "private"}
    assert call_local(client, "tp::when", {"db": "public"}) == {"db": "public"}
    # routed calls that want no answer
    engine.deliver(invoke("tp::when", {"db": "public"}, None))
    engine.deliver(invoke("tp::when", {"db": "private"}, None))
    wait_until(lambda: len(payload_events(spans, "tp::when")) == 6, what="the unanswered calls")
    events = payload_events(spans, "tp::when")
    assert len(events) == 6, events
    recorded = [json for json, _ in events if json is not None]
    assert len(recorded) == 3 and all("public" in json for json in recorded), events
    assert all((json is not None) == output for json, output in events), "the output follows the input's decision"


def test_the_predicate_decides_by_the_input_not_the_output(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    # answers what the predicate admits, whatever it is asked
    host(client, engine, "tp::when-input", lambda data: {"db": "public"}, trace_payloads=by_db)
    call_routed(engine, "tp::when-input", {"db": "private"}, "when-input-1")
    assert call_local(client, "tp::when-input", {"db": "private"}) == {"db": "public"}
    assert payload_events(spans, "tp::when-input") == [(None, False), (None, False)]


def test_the_predicate_gets_the_input_the_handler_gets(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    order: list[tuple[str, Any]] = []

    def predicate(data: Any) -> bool:
        order.append(("predicate", data))
        return True

    def handler(data: Any) -> Any:
        order.append(("handler", data))
        return data

    async def async_handler(data: Any) -> Any:
        order.append(("handler", data))
        return data

    host(client, engine, "tp::seen", handler, trace_payloads=predicate)
    host(client, engine, "tp::seen-async", async_handler, trace_payloads=predicate)
    call_routed(engine, "tp::seen", {"db": "a"}, "seen-1")
    call_local(client, "tp::seen", {"db": "b"})
    call_routed(engine, "tp::seen-async", {"db": "c"}, "seen-2")
    call_local(client, "tp::seen-async", {"db": "d"})
    # each call: the predicate, on the input the handler then gets
    assert order == [
        (step, {"db": db}) for db in ("a", "b", "c", "d") for step in ("predicate", "handler")
    ], order


def test_a_predicate_that_raises_records_nothing_and_the_call_answers(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    host(client, engine, "tp::raises", echo, trace_payloads=raises)
    assert call_routed(engine, "tp::raises", {"db": "a"}, "raises-1")["result"] == {"db": "a"}
    assert call_local(client, "tp::raises", {"db": "c"}) == {"db": "c"}
    assert payload_events(spans, "tp::raises") == [(None, False), (None, False)]


@pytest.mark.parametrize("exit_error", [SystemExit, KeyboardInterrupt])
def test_a_predicate_that_exits_records_nothing_and_the_call_answers(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter, exit_error: type[BaseException]
) -> None:
    def exits(data: Any) -> bool:
        raise exit_error()

    client = connect(engine)
    host(client, engine, "tp::exits", echo, trace_payloads=exits)
    assert call_routed(engine, "tp::exits", {"db": "a"}, "exits-1")["result"] == {"db": "a"}
    assert call_local(client, "tp::exits", {"db": "c"}) == {"db": "c"}
    # the worker still answers afterwards
    assert call_routed(engine, "tp::exits", {"db": "d"}, "exits-2")["result"] == {"db": "d"}
    assert payload_events(spans, "tp::exits") == [(None, False)] * 3


def test_a_raising_predicate_logs_no_part_of_the_input(caplog: pytest.LogCaptureFixture) -> None:
    def quotes(data: Any) -> bool:
        raise ValueError(f"cannot read {data['secret']}")

    with caplog.at_level(logging.DEBUG, logger="iii"):
        assert _records_payloads(True, True, quotes, {"secret": "a-person's-own-text"}) is False
    assert any("ValueError" in record.getMessage() for record in caplog.records), caplog.records
    assert "a-person's-own-text" not in caplog.text
    assert all(record.exc_info is None for record in caplog.records)


def test_a_started_coroutine_whose_cleanup_raises_records_nothing() -> None:
    async def suspended() -> bool:
        try:
            await asyncio.sleep(0)
            return True
        finally:
            raise RuntimeError("cleanup that raises")

    coroutine = suspended()
    coroutine.send(None)  # started and suspended: closing it runs its finally
    assert _records_payloads(True, True, lambda data: coroutine, {"db": "public"}) is False


def test_a_failed_call_without_payloads_keeps_its_error_status_and_exception(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)

    def fails(data: Any) -> Any:
        raise ValueError("boom")

    host(client, engine, "tp::off-fails", fails, trace_payloads=False)
    assert "error" in call_routed(engine, "tp::off-fails", {"db": "a"}, "fails-1")
    with pytest.raises(InvocationError):
        call_local(client, "tp::off-fails", {"db": "a"})
    failed = [s for s in spans.get_finished_spans() if s.name == "execute tp::off-fails"]
    assert len(failed) == 2
    for span in failed:
        names = [event.name for event in span.events]
        assert "exception" in names, names
        assert not any(name.startswith("iii.invocation.") for name in names), names
        assert span.status.status_code == trace.StatusCode.ERROR


def test_the_predicate_is_not_run_for_a_trace_that_is_not_sampled(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    predicate, asked = counting()
    host(client, engine, "tp::counted", echo, trace_payloads=predicate)
    answer = call_routed(engine, "tp::counted", {"db": "a"}, "counted-1", traceparent=UNSAMPLED)
    assert answer["result"] == {"db": "a"}
    assert asked == []
    call_routed(engine, "tp::counted", {"db": "a"}, "counted-2")
    assert asked == [{"db": "a"}]
    [events] = payload_events(spans, "tp::counted")
    assert events[0] is not None and events[1]


# ── `@fn` and a function with a marked schema ───────────────────────────────────────────


@pytest.fixture
def no_definitions(monkeypatch: pytest.MonkeyPatch) -> None:
    """The definitions and the clients of the process are the test's own."""
    monkeypatch.setattr(fn_module, "_DEFINITIONS", [])
    monkeypatch.setattr(invocation_context, "_CLIENTS", [])
    monkeypatch.setenv(INTERFACE_ENV, "")


class Query(BaseModel):
    db: str


def test_a_function_that_fn_defines_follows_its_option(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter, no_definitions: None
) -> None:
    @fn(function_id="tp::fn-off", trace_payloads=False)
    def off(data: Any) -> Any:
        return data

    # The handler gets the model; the predicate gets the payload as it arrived.
    @fn(function_id="tp::fn-when", trace_payloads=by_db)
    async def when(data: Query) -> dict[str, str]:
        return {"db": data.db}

    client = connect(engine)

    @fn(function_id="tp::fn-live", trace_payloads=by_db)  # defined while a client exists
    def live(data: Any) -> Any:
        return data

    for function_id in ("tp::fn-off", "tp::fn-when", "tp::fn-live"):
        engine.deliver(function_registered(function_id))
        state = client._functions[function_id].observe
        wait_until(lambda: state.local_dispatch, what=f"local dispatch of {function_id}")
        for db in ("public", "private"):
            assert call_routed(engine, function_id, {"db": db}, f"{function_id}-{db}")["result"] == {"db": db}
            assert call_local(client, function_id, {"db": db}) == {"db": db}
    assert payload_events(spans, "tp::fn-off") == [(None, False)] * 4
    for function_id in ("tp::fn-when", "tp::fn-live"):
        events = payload_events(spans, function_id)
        assert [recorded is not None and "public" in recorded and output for recorded, output in events] == (
            [True] * 2 + [False] * 2
        ), events
        assert events[2:] == [(None, False)] * 2
    assert not [key for frame in engine.frames_of("registerfunction") for key in frame if "trace" in key]


def test_fn_refuses_a_bad_option_where_it_is_written(no_definitions: None) -> None:
    async def admits(data: Any) -> bool:
        return True

    for bad, message in (("no", "bool or callable"), (admits, "synchronous")):
        with pytest.raises(TypeError, match=message):
            fn(echo, function_id="tp::fn-bad", trace_payloads=bad)  # type: ignore[call-overload]
    assert fn_module._DEFINITIONS == []


def test_a_marked_function_follows_its_option(engine_factory: Any, connect: Any, spans: InMemorySpanExporter) -> None:
    engine = engine_factory(
        ["observe.v1", "observe.v2", "local-dispatch.v1", "fx.context.v1", "fx.function-policy.v1", "fx.publication.v1"]
    )
    client = connect(engine)
    client.register_function("tp::marked", echo, request_format={"type": "object", "properties": {"ref": {"type": "string", "x-iii-function-ref": True}}}, trace_payloads=by_db)
    [frame] = engine.wait_for(
        lambda: [f for f in engine.frames_of("registerfunction") if f["id"] == "tp::marked"], what="the registration"
    )
    evidence = {"publication_id": frame["publication_id"], "fx_context": "ref-1"}
    engine.deliver({**function_registered("tp::marked"), "publication_id": frame["publication_id"]})
    settle(client, engine)
    assert not client._functions["tp::marked"].observe.local_dispatch
    for db in ("public", "private"):
        assert call_routed(engine, "tp::marked", {"db": db}, f"marked-{db}", **evidence)["result"] == {"db": db}
        engine.deliver(invoke("tp::marked", {"db": db}, None, **evidence))  # wants no answer
    wait_until(lambda: len(payload_events(spans, "tp::marked")) == 4, what="the unanswered calls")
    events = payload_events(spans, "tp::marked")
    recorded = [json for json, _ in events if json is not None]
    assert len(recorded) == 2 and all("public" in json for json in recorded), events
    assert all((json is not None) == output for json, output in events), events


def test_the_option_has_no_effect_on_an_http_function(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    """It runs no handler here, and the engine gets nothing of the option."""
    client = connect(engine)
    http = HttpInvocationConfig(url="https://example.com/invoke")
    predicate, asked = counting()
    client.register_function("tp::http", http)
    client.register_function("tp::http-off", http, trace_payloads=False)
    client.register_function("tp::http-when", http, trace_payloads=predicate)
    engine.wait_for(lambda: len(engine.frames_of("registerfunction")) == 3, what="the registrations")
    plain, *others = engine.frames_of("registerfunction")
    assert [{**frame, "id": "tp::http"} for frame in others] == [plain, plain]
    assert "error" in call_routed(engine, "tp::http-when", {"db": "public"}, "http-1")
    assert asked == []
    assert payload_events(spans, "tp::http-when") == []


def test_a_predicate_runs_inside_the_invocation_scope(
    engine_factory: Any, connect: Any, spans: InMemorySpanExporter
) -> None:
    """What a predicate calls keeps the limits (``fx_context``) of the call."""
    engine = engine_factory(
        ["observe.v1", "observe.v2", "local-dispatch.v1", "fx.context.v1", "fx.function-policy.v1", "fx.publication.v1"]
    )
    client = connect(engine)
    ran_here: list[Any] = []
    called: list[asyncio.Task[Any]] = []

    def predicate(data: Any) -> bool:
        void = client.call_async({"function_id": "other::void", "payload": 1, "action": CallAction.Void()})
        call = client.call_async({"function_id": "tp::target", "payload": 2})
        called.extend(asyncio.ensure_future(one) for one in (void, call))
        return True

    async def entry(data: Any) -> Any:
        return (await asyncio.gather(*called))[1]

    client.register_function("tp::target", ran_here.append)
    client.register_function("tp::entry", entry, trace_payloads=predicate)
    engine.wait_for(lambda: len(engine.frames_of("registerfunction")) == 2, what="the registrations")
    tokens = {f["id"]: f["publication_id"] for f in engine.frames_of("registerfunction")}
    for function_id, token in tokens.items():
        engine.deliver({**function_registered(function_id), "publication_id": token})
    settle(client, engine)

    def refuse(frame: dict[str, Any]) -> list[dict[str, Any]]:
        if frame.get("function_id") != "tp::target":
            return []
        error = {"code": "FX_DENIED", "message": "not permitted"}
        return [{"type": "invocationresult", "invocation_id": frame["invocation_id"], "error": error}]

    engine.on_frame = refuse
    evidence = {"publication_id": tokens["tp::entry"], "fx_context": "ref-1"}
    answer = call_routed(engine, "tp::entry", {}, "restricted", **evidence)
    assert answer["error"]["code"] == "FX_DENIED"
    calls = {f["function_id"]: f for f in engine.frames_of("invokefunction")}
    for function_id in ("other::void", "tp::target"):
        assert calls[function_id]["fx_context"] == "ref-1"
        assert calls[function_id]["caller"]["function_id"] == "tp::entry"
        assert calls[function_id]["caller"]["invocation_id"] == "restricted"
    assert ran_here == []


# ── error details ────────────────────────────────────────────────────────

#: Shared vectors every SDK runs (sdk/fixtures/trace).
ERROR_VECTORS = Path(__file__).resolve().parents[4] / "fixtures" / "trace" / "error-details.json"

#: What only the errors of the handlers say.
SECRET = "hunter2"
VOID = {"type": "void"}


class Sized(BaseModel):
    size: int


def fails(data: Any) -> Any:
    raise ValueError(f"bad {SECRET}")


async def async_fails(data: Any) -> Any:
    raise ValueError(f"bad {SECRET}")


def exits(data: Any) -> Any:
    raise SystemExit(f"bad {SECRET}")


def fails_with_a_code(data: Any) -> Any:
    raise InvocationError(
        code="BAD_INPUT", message=f"bad {SECRET}", stacktrace=f"at {SECRET}", details={"input": SECRET}
    )


def spans_of(spans: InMemorySpanExporter, function_id: str) -> list[ReadableSpan]:
    return [span for span in spans.get_finished_spans() if span.name == f"execute {function_id}"]


def attributes_of(span: ReadableSpan, event_name: str) -> list[dict[str, Any]]:
    return [dict(event.attributes or {}) for event in span.events if event.name == event_name]


def fail_routed_and_local(client: III, engine: FakeEngine, spans: InMemorySpanExporter, function_id: str) -> None:
    """Fails ``function_id`` routed, local, and routed without an answer; the
    caller gets the whole error."""
    error = call_routed(engine, function_id, {"db": "a"}, f"{function_id}-routed")["error"]
    assert SECRET in error["message"] and SECRET in error["stacktrace"], error
    with pytest.raises(InvocationError, match=SECRET) as raised:
        call_local(client, function_id, {"db": "a"})
    assert raised.value.code == error["code"]
    engine.deliver(invoke(function_id, {"db": "a"}, None))
    wait_until(lambda: len(spans_of(spans, function_id)) == 3, what=f"the spans of {function_id}")


@pytest.mark.parametrize("options", [{}, {"trace_error_details": True}])
@pytest.mark.parametrize("handler", [fails, async_fails])
def test_a_failed_call_records_its_errors_message_and_stacktrace(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter, handler: Any, options: dict[str, Any]
) -> None:
    client = connect(engine)
    host(client, engine, "ted::recorded", handler, **options)
    fail_routed_and_local(client, engine, spans, "ted::recorded")
    for span in spans_of(spans, "ted::recorded"):
        assert span.status.status_code == trace.StatusCode.ERROR
        assert span.status.description
        exception = attributes_of(span, "exception")[0]
        assert exception["exception.type"] == "ValueError"
        assert exception["exception.message"] == f"bad {SECRET}"
        assert SECRET in exception["exception.stacktrace"]
        [output] = attributes_of(span, "iii.invocation.output")
        assert json.loads(output["iii.payload.json"]) == {"error": f"bad {SECRET}"}


@pytest.mark.parametrize(
    ("handler", "error_type"),
    [
        (fails, "ValueError"),
        (async_fails, "ValueError"),
        (fails_with_a_code, "BAD_INPUT"),
        (exits, None),
    ],
)
@pytest.mark.parametrize("observed", [False, True])
def test_false_records_only_the_type_of_a_failed_calls_error(
    engine: FakeEngine,
    connect: Any,
    spans: InMemorySpanExporter,
    caplog: pytest.LogCaptureFixture,
    handler: Any,
    error_type: str | None,
    observed: bool,
) -> None:
    client = connect(engine)
    observers = [observer_info("o", "t::o", capture=["error"])] if observed else None
    host(client, engine, "ted::off", handler, observers, trace_error_details=False)
    fail_routed_and_local(client, engine, spans, "ted::off")
    for span in spans_of(spans, "ted::off"):
        assert span.status.status_code == trace.StatusCode.ERROR
        assert not span.status.description
        [exception] = attributes_of(span, "exception")
        assert list(exception) == ["exception.type"]
        if error_type is not None:
            assert exception["exception.type"] == error_type
        assert SECRET not in span.to_json()
        # the payloads stay `trace_payloads`' to decide
        assert attributes_of(span, "iii.invocation.input")
        [output] = attributes_of(span, "iii.invocation.output")
        assert output["iii.payload.ok"] is False
    assert SECRET not in caplog.text


def test_false_records_what_the_shared_vectors_say(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    cases = json.loads(ERROR_VECTORS.read_text(encoding="utf-8"))["cases"]
    assert len(cases) >= 3, ERROR_VECTORS
    client = connect(engine)
    for n, case in enumerate(cases):
        note, error, expect = case["note"], case["error"], case["expect"]
        function_id = f"ted::vector-{n}"

        def handler(data: Any, error: dict[str, str] = error) -> Any:
            raise InvocationError(**error)

        host(client, engine, function_id, handler, trace_error_details=False)
        answer = call_routed(engine, function_id, {}, f"vector-{n}")["error"]
        with pytest.raises(InvocationError) as raised:
            call_local(client, function_id, {})
        assert {"code": answer["code"], "message": answer["message"]} == expect["caller"], note
        assert {"code": raised.value.code, "message": raised.value.message} == expect["caller"], note

        recorded = spans_of(spans, function_id)
        assert len(recorded) == 2, note
        for span in recorded:
            assert (span.status.status_code == trace.StatusCode.ERROR) is expect["status"]["error"], note
            assert (span.status.description or "") == expect["status"]["description"], note
            assert attributes_of(span, "exception") == [expect["exception"]], note
            [output] = attributes_of(span, "iii.invocation.output")
            assert json.loads(output["iii.payload.json"]) == expect["output"]["json"], note
            assert output["iii.payload.ok"] is expect["output"]["ok"], note


def test_false_names_a_code_only_an_sdk_error_carries() -> None:
    assert _error_type(ObserveRejection("ROUTE_CONFLICT", SECRET)) == "ROUTE_CONFLICT"
    assert _error_type(InvocationError(code="", message=SECRET)) == "iii.errors.InvocationError"
    assert _error_type(SystemExit(SECRET)) == "SystemExit"  # its `code` is the text


def test_false_leaves_a_call_that_succeeds_alone_and_stays_off_the_wire(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter
) -> None:
    client = connect(engine)
    host(client, engine, "ted::ok", echo, trace_error_details=False)
    assert call_routed(engine, "ted::ok", {"db": "a"}, "ok-1")["result"] == {"db": "a"}
    [span] = spans_of(spans, "ted::ok")
    assert span.status.status_code == trace.StatusCode.OK
    [(recorded, output)] = payload_events(spans, "ted::ok")
    assert recorded is not None and output
    [frame] = [f for f in engine.frames_of("registerfunction") if f.get("id") == "ted::ok"]
    assert not any("trace" in key for key in frame), frame


@pytest.mark.parametrize("observed", [False, True])
def test_false_marks_a_call_failed_whose_result_cannot_be_recorded(
    engine: FakeEngine,
    connect: Any,
    spans: InMemorySpanExporter,
    caplog: pytest.LogCaptureFixture,
    observed: bool,
) -> None:
    class Unprintable:
        def __str__(self) -> str:
            raise RuntimeError(f"bad {SECRET}")

    client = connect(engine)
    observers = [observer_info("o", "t::o", capture=["error"])] if observed else None
    host(client, engine, "ted::unprintable", lambda _data: Unprintable(), observers, trace_error_details=False)
    # the call is answered, with the whole error
    assert SECRET in call_routed(engine, "ted::unprintable", {}, "unprintable-1")["error"]["message"]
    [span] = spans_of(spans, "ted::unprintable")
    assert span.status.status_code == trace.StatusCode.ERROR
    assert not span.status.description
    assert attributes_of(span, "exception") == [{"exception.type": "RuntimeError"}]
    assert SECRET not in span.to_json()
    gc.collect()  # asyncio logs a failure nobody read when its task is freed
    assert SECRET not in caplog.text


def test_a_deliver_hooks_error_is_kept_out_too(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    client = connect(engine)

    def deliver(call: Any, observers: Any) -> Any:
        raise ValueError(f"bad {SECRET}")

    client.on_observation_deliver("ted::hook", deliver)
    host(client, engine, "ted::hook", echo, trace_error_details=False)
    assert SECRET in call_routed(engine, "ted::hook", {}, "hook-1")["error"]["message"]
    [span] = spans_of(spans, "ted::hook")
    assert SECRET not in span.to_json()
    assert "on_observation_deliver of ted::hook: ValueError" in caplog.text
    assert SECRET not in caplog.text


@pytest.mark.parametrize("details", [True, False])
@pytest.mark.parametrize("handler", [fails, async_fails])
def test_the_log_of_a_failed_call_nobody_waits_for(
    engine: FakeEngine, connect: Any, caplog: pytest.LogCaptureFixture, handler: Any, details: bool
) -> None:
    client = connect(engine)
    host(client, engine, "ted::void", handler, trace_error_details=details)
    client.call({"function_id": "ted::void", "payload": {}, "action": VOID})
    engine.deliver(invoke("ted::void", {}, None))

    def failures() -> list[str]:
        logged = [record.getMessage() for record in caplog.records]
        return [line for line in logged if line.startswith(("Error invoking function", "Error in fire-and-forget"))]

    wait_until(lambda: len(failures()) == 2, what="the log of both calls")
    for line in failures():
        assert (SECRET in line) is details, line
        assert details or line.endswith(": ValueError"), line


def test_false_keeps_an_error_out_of_the_log_once_the_caller_left(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    client = connect(engine)
    started, callers_left = asyncio.Event(), asyncio.Event()

    async def fails_late(data: Any) -> Any:
        started.set()
        await callers_left.wait()
        raise ValueError(f"bad {SECRET}")

    host(client, engine, "ted::late", fails_late, trace_error_details=False)

    def logged() -> list[str]:
        lines = [record.getMessage() for record in caplog.records]
        return [line for line in lines if line.startswith("Error in background task")]

    async def leave() -> None:
        with pytest.raises(InvocationError, match="timed out"):
            await client.call_async({"function_id": "ted::late", "payload": {}, "timeout_ms": 5})
        await started.wait()
        started.clear()
        cancelled = asyncio.ensure_future(client.call_async({"function_id": "ted::late", "payload": {}}))
        await started.wait()
        cancelled.cancel()
        with pytest.raises(asyncio.CancelledError):
            await cancelled
        callers_left.set()
        while len(spans_of(spans, "ted::late")) < 2 or len(logged()) < 2:
            await asyncio.sleep(0.001)

    asyncio.run(asyncio.wait_for(leave(), timeout=10))
    gc.collect()  # asyncio logs a failure nobody read when its task is freed
    assert logged() == ["Error in background task: ValueError"] * 2
    assert SECRET not in caplog.text


def test_false_applies_to_a_function_that_fn_defines(
    engine: FakeEngine,
    connect: Any,
    spans: InMemorySpanExporter,
    caplog: pytest.LogCaptureFixture,
    no_definitions: None,
) -> None:
    # A payload the model refuses is quoted by the error, which `trace_payloads` keeps off the span.
    @fn(function_id="ted::fn", trace_payloads=False, trace_error_details=False)
    def sized(data: Sized) -> int:
        return data.size

    client = connect(engine)
    engine.deliver(function_registered("ted::fn"))
    wait_until(lambda: client._functions["ted::fn"].observe.local_dispatch, what="local dispatch")
    assert SECRET in call_routed(engine, "ted::fn", {"size": SECRET}, "fn-1")["error"]["message"]
    with pytest.raises(InvocationError, match=SECRET):
        call_local(client, "ted::fn", {"size": SECRET})
    for span in spans_of(spans, "ted::fn"):
        assert span.status.status_code == trace.StatusCode.ERROR
        assert SECRET not in span.to_json()
    assert len(spans_of(spans, "ted::fn")) == 2
    assert SECRET not in caplog.text


def test_false_applies_to_a_marked_function(
    engine_factory: Any, connect: Any, spans: InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    """Its calls go through the engine, and carry the limits of their chain (``fx_context``)."""
    engine = engine_factory(
        ["observe.v1", "observe.v2", "local-dispatch.v1", "fx.context.v1", "fx.function-policy.v1", "fx.publication.v1"]
    )
    client = connect(engine)
    marked = {"type": "object", "properties": {"ref": {"type": "string", "x-iii-function-ref": True}}}
    client.register_function("ted::marked", fails, request_format=marked, trace_error_details=False)
    [frame] = engine.wait_for(
        lambda: [f for f in engine.frames_of("registerfunction") if f["id"] == "ted::marked"], what="the registration"
    )
    evidence = {"publication_id": frame["publication_id"], "fx_context": "ref-1"}
    engine.deliver({**function_registered("ted::marked"), "publication_id": frame["publication_id"]})
    settle(client, engine)
    assert SECRET in call_routed(engine, "ted::marked", {}, "marked-1", **evidence)["error"]["message"]
    engine.deliver(invoke("ted::marked", {}, None, **evidence))  # wants no answer
    wait_until(lambda: "Error in fire-and-forget" in caplog.text, what="the log of the unanswered call")
    assert len(spans_of(spans, "ted::marked")) == 2
    for span in spans_of(spans, "ted::marked"):
        assert SECRET not in span.to_json()
    assert SECRET not in caplog.text


def test_refuses_a_trace_error_details_that_is_not_a_bool(
    engine: FakeEngine, connect: Any, no_definitions: None
) -> None:
    with pytest.raises(TypeError, match="trace_error_details"):
        fn(echo, function_id="ted::bad", trace_error_details="no")  # type: ignore[call-overload]
    assert fn_module._DEFINITIONS == []
    client = connect(engine)
    with pytest.raises(TypeError, match="trace_error_details"):
        client.register_function("ted::bad", echo, trace_error_details="no")
    assert "ted::bad" not in client._functions


# ── the process switch ───────────────────────────────────────────────────


@pytest.mark.parametrize("value", ["1", "true"])
def test_the_process_switch_wins_over_every_function(
    engine: FakeEngine, connect: Any, spans: InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, value: str
) -> None:
    monkeypatch.setenv("III_DISABLE_TRACE_PAYLOADS", value)
    client = connect(engine)
    host(client, engine, "tp::on", echo, trace_payloads=True)
    predicate, asked = counting()
    host(client, engine, "tp::counted", echo, trace_payloads=predicate)
    call_routed(engine, "tp::on", {"db": "a"}, "on-1")
    call_routed(engine, "tp::counted", {"db": "a"}, "counted-1")
    assert call_local(client, "tp::counted", {"db": "b"}) == {"db": "b"}
    # the spans are there, without payloads; the predicate was not asked
    assert payload_events(spans, "tp::on") == [(None, False)]
    assert payload_events(spans, "tp::counted") == [(None, False), (None, False)]
    assert asked == []
