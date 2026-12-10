"""iii fx: how the SDK reads III_FX, the ceiling that compose gives the worker (the cases that every SDK runs)."""

from __future__ import annotations

import json
import threading
from pathlib import Path
from typing import Any

import pytest
from observe_fake_engine import FakeEngine

from iii import InitOptions, register_worker
from iii._fx_env import FX_ENV, parse_fx_env
from iii.iii import III

CASES = Path(__file__).resolve().parents[4] / "fixtures" / "fx" / "iii-fx-cases.json"
_cases: list[dict[str, Any]] = json.loads(CASES.read_text())["cases"]


def test_has_the_cases() -> None:
    assert len(_cases) >= 20


@pytest.mark.parametrize("case", _cases, ids=[c["name"] for c in _cases])
def test_shared_case(case: dict[str, Any]) -> None:
    expect = case["expect"]
    if "error" in expect:
        with pytest.raises(ValueError) as raised:
            parse_fx_env(case.get("env"))
        assert expect["error"] in str(raised.value)
    else:
        assert parse_fx_env(case.get("env")) == expect["fx"]


def _register_data(engine: FakeEngine) -> dict[str, Any]:
    [frame] = [f for f in engine.frames_of("invokefunction") if f["function_id"] == "engine::workers::register"]
    return frame["data"]


def test_fx_goes_beside_isolation_read_once_at_the_start(
    engine: FakeEngine,
    connect: Any,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(FX_ENV, '{"ceiling":"self-declared"}')
    client = connect(engine)
    # A change after the start does not count.
    monkeypatch.setenv(FX_ENV, '{"ceiling":"confirmed"}')
    assert _register_data(engine)["fx"] == {"ceiling": "self-declared"}
    assert client._get_worker_metadata()["fx"] == {"ceiling": "self-declared"}


def test_no_fx_key_when_iii_fx_is_not_set(
    engine: FakeEngine,
    connect: Any,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv(FX_ENV, raising=False)
    connect(engine)
    assert "fx" not in _register_data(engine)


def test_a_bad_iii_fx_stops_the_worker_at_the_start(
    engine: FakeEngine,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(FX_ENV, '{"ceiling":"Confirmed"}')
    threads = threading.active_count()
    with pytest.raises(ValueError, match='III_FX "ceiling" must be one of'):
        register_worker(engine.url, InitOptions(worker_name="fx-bad"))
    with pytest.raises(ValueError, match="III_FX"):
        III(engine.url, InitOptions(worker_name="fx-bad"))
    # Nothing started: no thread, no socket.
    assert threading.active_count() == threads
    assert engine.sockets == []


def test_a_deeply_nested_iii_fx_is_a_value_error() -> None:
    deep = '{"ceiling":' + "[" * 100_000 + "0" + "]" * 100_000 + "}"
    with pytest.raises(ValueError, match="III_FX is not valid JSON"):
        parse_fx_env(deep)


def test_a_value_too_deep_to_show_is_still_a_value_error(monkeypatch: pytest.MonkeyPatch) -> None:
    # A value that json.loads takes but json.dumps cannot show again (on 3.10
    # and 3.11, an array nested 994 deep): the error must still name III_FX.
    def too_deep(*_args: Any, **_kwargs: Any) -> str:
        raise RecursionError("maximum recursion depth exceeded")

    monkeypatch.setattr("iii._fx_env.json.dumps", too_deep)
    with pytest.raises(ValueError, match="III_FX must be a JSON object"):
        parse_fx_env("[[1]]")
