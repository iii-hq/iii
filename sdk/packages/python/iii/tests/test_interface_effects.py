"""The SDK reads the ``interface.json`` of the worker, and sends what the file
says about a function with the registration of that function."""

from __future__ import annotations

import json
import sys
from collections.abc import Callable, Iterator
from pathlib import Path
from types import ModuleType
from typing import Any

import pytest
from observe_fake_engine import FakeEngine

from iii.iii import III
from iii.interface import INTERFACE_ENV, forget_interface, listed_effects, read_interface

INTERFACE = {
    "worker": "notes",
    "functions": [
        {
            "id": "notes::delete",
            "grade": "confirmed",
            "laws": [],
            "effects": [
                {"kind": "delete", "name": "notes:Notes", "place": {"memory": "notes"}, "grade": "ran"},
                {"kind": "call", "function": "audit::record", "grade": "seen"},
                {"kind": "write", "name": "audit:AuditLog", "by": "audit::record"},
            ],
        },
        {"id": "notes::save", "grade": "confirmed", "laws": ["idempotent"], "effects": []},
        {"id": "state::get", "grade": "unknown", "laws": None, "effects": None},
    ],
}


@pytest.fixture(autouse=True)
def _read_again(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    monkeypatch.delenv(INTERFACE_ENV, raising=False)
    forget_interface()
    yield
    forget_interface()


def test_each_function_gets_its_own_effects_its_grade_and_its_laws() -> None:
    functions = read_interface(json.dumps(INTERFACE))
    assert functions["notes::delete"] == {
        # The copy of what `audit::record` does stays out.
        "list": [
            {"kind": "delete", "name": "notes:Notes", "place": {"memory": "notes"}, "grade": "ran"},
            {"kind": "call", "function": "audit::record", "grade": "seen"},
        ],
        "grade": "confirmed",
        "laws": [],
    }
    assert functions["notes::save"] == {"list": [], "grade": "confirmed", "laws": ["idempotent"]}
    # A function with no effects in the file is not known.
    assert "state::get" not in functions


def test_the_file_is_in_the_folder_of_the_program(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    (tmp_path / "interface.json").write_text(json.dumps(INTERFACE))
    program = ModuleType("__main__")
    program.__file__ = str(tmp_path / "worker.py")
    monkeypatch.setitem(sys.modules, "__main__", program)
    assert listed_effects("notes::save") == {"list": [], "grade": "confirmed", "laws": ["idempotent"]}


def test_an_empty_variable_is_no_file(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    (tmp_path / "interface.json").write_text(json.dumps(INTERFACE))
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv(INTERFACE_ENV, "")
    assert listed_effects("notes::save") is None


def test_no_file_gives_no_list(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(INTERFACE_ENV, str(tmp_path / "missing.json"))
    assert listed_effects("notes::save") is None


@pytest.mark.parametrize("text", ["not json", '{"worker": "notes"}', "[]", "\xff"])
def test_a_file_that_is_not_an_interface_gives_no_list_and_a_warning(
    text: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    file = tmp_path / "interface.json"
    file.write_bytes(text.encode("latin-1"))
    monkeypatch.setenv(INTERFACE_ENV, str(file))
    with caplog.at_level("WARNING", logger="iii.interface"):
        assert listed_effects("notes::save") is None
    assert "is not a valid interface" in caplog.text


def test_the_list_goes_with_the_registration(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    engine: FakeEngine,
    connect: Callable[..., III],
) -> None:
    file = tmp_path / "interface.json"
    file.write_text(json.dumps(INTERFACE))
    monkeypatch.setenv(INTERFACE_ENV, str(file))
    client = connect(engine)
    client.register_function("notes::save", lambda data: None)
    client.register_function("notes::other", lambda data: None)

    def sent() -> dict[str, Any] | None:
        frames = {frame["id"]: frame for frame in engine.frames_of("registerfunction")}
        return frames if {"notes::save", "notes::other"} <= frames.keys() else None

    frames = engine.wait_for(sent, what="the two registrations")
    assert frames["notes::save"]["effects"] == {"list": [], "grade": "confirmed", "laws": ["idempotent"]}
    assert "effects" not in frames["notes::other"]
