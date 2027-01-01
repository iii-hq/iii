"""Worker FX input and registration, including the shared SDK fixture."""

from __future__ import annotations

import json
import logging
import threading
from pathlib import Path
from typing import Any

import pytest
from observe_fake_engine import FakeEngine

from iii import FxOptions, InitOptions, register_worker
from iii._fx_env import FX_ENV, parse_fx_env, parse_fx_option
from iii.iii import III
from iii.iii_types import SDK_FEATURES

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


def _registrations(engine: FakeEngine) -> list[dict[str, Any]]:
    return [f["data"] for f in engine.frames_of("invokefunction") if f["function_id"] == "engine::workers::register"]


def _register_data(engine: FakeEngine) -> dict[str, Any]:
    [data] = _registrations(engine)
    return data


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


@pytest.mark.parametrize("env", [None, ""])
def test_no_fx_key_when_iii_fx_is_not_configured(
    engine: FakeEngine,
    connect: Any,
    monkeypatch: pytest.MonkeyPatch,
    env: str | None,
) -> None:
    if env is None:
        monkeypatch.delenv(FX_ENV, raising=False)
    else:
        monkeypatch.setenv(FX_ENV, env)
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


@pytest.mark.parametrize("ceiling", [None, "confirmed"])
def test_option_effect_sets_fill_missing_env_effect_sets(
    engine: FakeEngine,
    connect: Any,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    ceiling: str | None,
) -> None:
    if ceiling is None:
        monkeypatch.delenv(FX_ENV, raising=False)
    else:
        monkeypatch.setenv(FX_ENV, json.dumps({"ceiling": ceiling}))
    monkeypatch.setenv("III_ISOLATION", "mock-isolation")
    read = ["order_items-2.v2", "Audit:Events", "orders:🐱", "orders:\ufffd", "orders:e\u0301"]
    fx: FxOptions = {
        "allowed_effects": [
            {
                "name": "2.read_only",
                "grade": "proven",
                "effects": {"read": read, "write": [], "delete": "all", "io": True},
                "unknown": ["Legacy::nested-module::_get"],
            },
        ],
    }
    expected: dict[str, Any] = json.loads(json.dumps(fx))
    if ceiling is not None:
        expected["ceiling"] = ceiling
    connect(engine, fx=fx, worker_description="FX registration test")
    data = _register_data(engine)
    assert data["fx"] == expected
    assert data["isolation"] == "mock-isolation"
    assert data["description"] == "FX registration test"
    assert data["features"] == list(SDK_FEATURES)

    # A nested caller mutation must not change what is sent on reconnect.
    read.clear()
    fx["allowed_effects"][0]["effects"]["read"] = "all"
    fx["allowed_effects"].clear()
    engine.drop()
    engine.wait_for(lambda: len(_registrations(engine)) == 2, what="worker re-registration")
    assert _registrations(engine)[1]["fx"] == expected
    assert not any("InitOptions.fx" in record.message for record in caplog.records)


@pytest.mark.parametrize("with_option", [False, True])
def test_env_effect_sets_are_registered_and_win_over_option_effect_sets(
    engine: FakeEngine,
    connect: Any,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    with_option: bool,
) -> None:
    env_fx = {
        "ceiling": "unknown",
        "allowed_effects": [
            {
                "name": "from-env",
                "grade": "enforced",
                "effects": {"connects": ["orders:Db_URL.1-x"]},
                "unknown": "all",
            },
        ],
    }
    option_fx: FxOptions = {"allowed_effects": [{"name": "from-option", "grade": "declared", "effects": {}}]}
    monkeypatch.setenv(FX_ENV, json.dumps(env_fx))
    with caplog.at_level(logging.WARNING, logger="iii.iii"):
        connect(engine, fx=option_fx if with_option else None)
        assert _register_data(engine)["fx"] == env_fx
        monkeypatch.delenv(FX_ENV)
        engine.drop()
        engine.wait_for(lambda: len(_registrations(engine)) == 2, what="worker re-registration")
        assert _registrations(engine)[1]["fx"] == env_fx
    warnings = [record.message for record in caplog.records if "InitOptions.fx" in record.message]
    assert len(warnings) == int(with_option)
    if with_option:
        assert FX_ENV in warnings[0]


@pytest.mark.parametrize(
    ("env", "option", "error"),
    [
        (None, {"allowed_effects": [], "ceiling": "confirmed"}, "InitOptions.fx"),
        (None, {}, "InitOptions.fx"),
        (None, {"allowed_effects": None}, 'InitOptions.fx "allowed_effects"'),
        (
            json.dumps({"allowed_effects": [{"name": "effect_set", "grade": "declared", "effects": {"read": ["orders:\ud800"]}}]}),
            None,
            'III_FX "allowed_effects"',
        ),
        (
            None,
            {"allowed_effects": [{"name": "effect_set", "grade": "declared", "effects": {"write": ["\udc00:Events"]}}]},
            'InitOptions.fx "allowed_effects"',
        ),
        ('{"allowed_effects":[{"name":"env","grade":"declared","effects":{}}]}', {"allowed_effects": []}, 'InitOptions.fx "allowed_effects"'),
        ('{"allowed_effects":null}', {"allowed_effects": [{"name": "opt", "grade": "declared", "effects": {}}]}, 'III_FX "allowed_effects"'),
    ],
)
def test_invalid_fx_fails_before_startup(
    engine: FakeEngine,
    monkeypatch: pytest.MonkeyPatch,
    env: str | None,
    option: FxOptions | None,
    error: str,
) -> None:
    if env is None:
        monkeypatch.delenv(FX_ENV, raising=False)
    else:
        monkeypatch.setenv(FX_ENV, env)

    def fail_thread_start(*_args: Any, **_kwargs: Any) -> None:
        pytest.fail("FX validation must run before starting the connection thread")

    monkeypatch.setattr(threading.Thread, "start", fail_thread_start)
    for start in (III, register_worker):
        with pytest.raises(ValueError) as raised:
            start(engine.url, InitOptions(fx=option))
        assert error in str(raised.value)
    assert engine.sockets == []


@pytest.mark.parametrize(
    "fields",
    [
        {"name": None},
        {"grade": None},
        {"effects": None},
        {"effects": {"read": None}},
        {"effects": {"read": ["-orders"]}},
        {"effects": {"write": ["orders::Events"]}},
        {"effects": {"delete": [1]}},
        {"effects": {"connects": ["orders:bad/key"]}},
        {"effects": {"io": 1}},
        {"effects": {"io": None}},
        {"unknown": None},
        {"unknown": ["legacy::::get"]},
        {"unknown": ["legacy::get", "legacy::get"]},
    ],
)
def test_invalid_nested_effect_sets_are_rejected_in_both_sources(fields: dict[str, Any]) -> None:
    fx = {"allowed_effects": [{"name": "effect_set", "grade": "declared", "effects": {}, **fields}]}
    with pytest.raises(ValueError, match='III_FX "allowed_effects"'):
        parse_fx_env(json.dumps(fx))
    with pytest.raises(ValueError, match=r'InitOptions\.fx "allowed_effects"'):
        parse_fx_option(fx)


@pytest.mark.parametrize("grade", ["enforced", "proven"])
def test_policy_only_grades_are_not_ceilings(grade: str) -> None:
    with pytest.raises(ValueError, match='III_FX "ceiling"'):
        parse_fx_env(json.dumps({"ceiling": grade}))
