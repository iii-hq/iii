"""``current_client``: the client of the handler, else the only client of the
process, else an error."""

from __future__ import annotations

import asyncio
import contextvars
import itertools
import json
import threading
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest
from observe_fake_engine import FakeEngine, answers, function_registered, invoke, wait_until

import iii.invocation_context as invocation_context
from iii import current_client
from iii.iii import III

CASES = Path(__file__).resolve().parents[4] / "fixtures" / "fx" / "current-client-cases.json"
_cases: list[dict[str, Any]] = json.loads(CASES.read_text())["cases"]

Answer = tuple[str, Any]  # ("client", III) or ("error", message)


def _answer() -> Answer:
    try:
        return ("client", current_client())
    except RuntimeError as error:
        return ("error", str(error))


@pytest.fixture(autouse=True)
def no_client(monkeypatch: pytest.MonkeyPatch) -> None:
    """The rule counts every client of the process: other tests' clients stay out."""
    monkeypatch.setattr(invocation_context, "_CLIENTS", [])


_ids = itertools.count()


def _in_handler(client: III, engine: FakeEngine, handler_of: Callable[[dict[str, Answer]], Any]) -> Answer:
    """Runs a handler of ``client`` for an invocation from ``engine``; ``handler_of``
    makes the handler, which puts its answer in the dict it gets."""
    n = next(_ids)
    function_id, invocation_id = f"ask::{n}", f"i-{n}"
    seen: dict[str, Answer] = {}
    ref = client.register_function(function_id, handler_of(seen))
    engine.deliver(invoke(function_id, {}, invocation_id))
    wait_until(lambda: answers(engine, invocation_id), what=f"the answer to {function_id}")
    ref.unregister()
    return seen["answer"]


def _sync_handler(seen: dict[str, Answer]) -> Callable[[Any], Any]:
    def handler(_data: Any) -> None:
        seen["answer"] = _answer()

    return handler


def _async_handler(seen: dict[str, Answer]) -> Callable[[Any], Any]:
    async def handler(_data: Any) -> None:
        await asyncio.sleep(0)  # still in the handler after an await
        seen["answer"] = _answer()

    return handler


def test_has_the_cases() -> None:
    assert len(_cases) >= 9


@pytest.mark.parametrize("case", _cases, ids=[c["name"] for c in _cases])
def test_shared_case(
    case: dict[str, Any], connect: Callable[..., III], engine_factory: Callable[..., FakeEngine]
) -> None:
    assert _answer()[0] == "error" and "no iii client" in _answer()[1]
    made: dict[str, tuple[III, FakeEngine]] = {}
    for step in case["steps"]:
        if step["step"] == "make":
            engine = engine_factory()
            made[step["client"]] = (connect(engine), engine)
        elif step["step"] == "shutdown":
            made[step["client"]][0].shutdown()
        elif step["step"] == "ask":
            of = step["in_handler_of"]
            got = _answer() if of is None else _in_handler(*made[of], _async_handler)
            expect = step["expect"]
            if "client" in expect:
                assert got == ("client", made[expect["client"]][0]), got
            else:
                assert got[0] == "error" and expect["error"] in got[1], got
        else:
            raise AssertionError(f"unknown step {step['step']}")
    # The `connect` fixture shuts down the clients that are left.


@pytest.fixture
def two(
    connect: Callable[..., III], engine_factory: Callable[..., FakeEngine]
) -> Iterator[list[tuple[III, FakeEngine]]]:
    made = []
    for _ in range(2):
        engine = engine_factory()
        made.append((connect(engine), engine))
    yield made


def test_a_sync_handler_on_its_own_thread_has_the_client_that_runs_it(two: list[tuple[III, FakeEngine]]) -> None:
    (a, a_engine), (b, b_engine) = two
    assert _in_handler(a, a_engine, _sync_handler) == ("client", a)
    assert _in_handler(b, b_engine, _sync_handler) == ("client", b)


def test_a_thread_keeps_the_client_only_with_the_context_of_the_handler(two: list[tuple[III, FakeEngine]]) -> None:
    _, (b, b_engine) = two

    def handler_of(seen: dict[str, Answer]) -> Callable[[Any], None]:
        def handler(_data: Any) -> None:
            def ask(key: str) -> None:
                seen[key] = _answer()

            ctx = contextvars.copy_context()
            kept = threading.Thread(target=ctx.run, args=(ask, "kept"))
            lost = threading.Thread(target=ask, args=("lost",))
            for thread in (kept, lost):
                thread.start()
                thread.join()
            seen["answer"] = ("both", (seen["kept"], seen["lost"]))

        return handler

    _, (kept, lost) = _in_handler(b, b_engine, handler_of)
    assert kept == ("client", b)
    assert lost[0] == "error" and "this process has 2 iii clients" in lost[1], lost


def test_a_local_call_runs_its_handler_on_the_client_that_hosts_it(two: list[tuple[III, FakeEngine]]) -> None:
    _, (b, b_engine) = two
    seen: dict[str, Answer] = {}
    b.register_function("b::where", _sync_handler(seen))
    b_engine.deliver(function_registered("b::where"))
    wait_until(lambda: b._functions["b::where"].observe.confirmed, what="functionregistered")
    b_engine.clear()
    b.call({"function_id": "b::where", "payload": {}})
    assert seen["answer"] == ("client", b)
    assert [f for f in b_engine.frames_of("invokefunction") if f.get("function_id") == "b::where"] == []
