"""iii fx: how the SDK finds and reads `interface.json` (the cases that every SDK runs)."""

import json
from pathlib import Path
from typing import Any

import pytest

import iii.iii as iii_module
from iii import InitOptions
from iii._interface import INTERFACE_ENV, Interface, locate
from iii.iii import III

CASES = Path(__file__).resolve().parents[4] / "fixtures" / "fx" / "interface-cases.json"
_cases: list[dict[str, Any]] = json.loads(CASES.read_text())["cases"]


def test_has_the_cases() -> None:
    assert len(_cases) >= 8


def _write(root: Path, files: dict[str, Any]) -> None:
    for path, content in files.items():
        file = root / path
        if content is None:
            file.unlink()
            continue
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(content if isinstance(content, str) else json.dumps(content))


@pytest.mark.parametrize("case", _cases, ids=[c["name"] for c in _cases])
def test_shared_case(case: dict[str, Any], tmp_path: Path) -> None:
    root = tmp_path.resolve()
    _write(root, case["files"])
    program = root / case["program"]
    program.mkdir(parents=True, exist_ok=True)
    env = case.get("env")
    if env:
        env = str(root / env)

    interface, warning = Interface.load(locate(env, program))
    assert (warning is not None) == case["expect"]["start_warning"], warning
    assert case["expect"].get("reason", "") in (warning or "")
    if "after_start" in case:
        _write(root, case["after_start"])

    effects: dict[str, Any] = {}
    warned: list[str] = []
    for function_id in case["register"]:
        sent, function_warning = interface.effects(function_id)
        effects[function_id] = sent
        if warning is not None:
            assert interface.schemas(function_id) == (None, None)
        if function_warning:
            warned.append(function_id)
    assert effects == case["expect"]["effects"]
    assert warned == case["expect"]["warned"]


def test_a_file_nested_too_deep_is_invalid(tmp_path: Path) -> None:
    # Deeper than the recursion limit of the parser: one warning, not an error.
    file = tmp_path / "interface.json"
    depth = 100_000
    file.write_text('{"functions":[{"id":"notes::save","effects":' + "[" * depth + "]" * depth + "}]}")

    interface, warning = Interface.load(locate(str(file), tmp_path))

    assert warning is not None
    assert interface.effects("notes::save") == (None, None)


def test_a_registration_takes_its_entry(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    file = tmp_path / "interface.json"
    file.write_text(
        json.dumps(
            {
                "functions": [
                    {
                        "id": "notes::save",
                        "grade": "confirmed",
                        "laws": ["idempotent"],
                        "effects": [{"kind": "write", "name": "notes:Notes"}],
                    }
                ]
            }
        )
    )
    monkeypatch.setenv(INTERFACE_ENV, str(file))
    monkeypatch.setattr("iii_helpers.observability.telemetry.init_otel", lambda **kwargs: None)

    async def no_connect(_: str, **kwargs: object) -> Any:
        raise OSError("offline")

    monkeypatch.setattr(iii_module.websockets, "connect", no_connect)
    client = III("ws://fake", InitOptions())
    try:
        client.register_function("notes::save", lambda data: data)
        client.register_function("notes::other", lambda data: data)
        # The message kept in memory is the one that a reconnect sends.
        saved = client._functions["notes::save"].message.model_dump(by_alias=True, exclude_none=True)
        assert saved["effects"] == {
            "list": [{"kind": "write", "name": "notes:Notes"}],
            "grade": "confirmed",
            "laws": ["idempotent"],
        }
        other = client._functions["notes::other"].message.model_dump(by_alias=True, exclude_none=True)
        assert "effects" not in other
    finally:
        client.shutdown()


def test_a_registration_takes_the_schemas_of_its_entry_last(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    request = {"type": "object", "title": "request of the file"}
    response = {"type": "object", "title": "response of the file"}
    file = tmp_path / "interface.json"
    file.write_text(
        json.dumps(
            {
                "functions": [
                    {"id": f"notes::{name}", "request": request, "response": response}
                    for name in ("plain", "typed", "given")
                ]
                + [{"id": "notes::null", "request": None, "response": None}]
            }
        )
    )
    monkeypatch.setenv(INTERFACE_ENV, str(file))
    monkeypatch.setattr("iii_helpers.observability.telemetry.init_otel", lambda **kwargs: None)

    async def no_connect(_: str, **kwargs: object) -> Any:
        raise OSError("offline")

    monkeypatch.setattr(iii_module.websockets, "connect", no_connect)

    def typed(data: int) -> str:
        return str(data)

    client = III("ws://fake", InitOptions())
    try:
        client.register_function("notes::plain", lambda data: data)
        client.register_function("notes::typed", typed)
        client.register_function(
            "notes::given", lambda data: data, request_format={"type": "string"}, response_format={"type": "null"}
        )
        client.register_function("notes::null", lambda data: data)

        def sent(function_id: str) -> dict[str, Any]:
            return client._functions[function_id].message.model_dump(by_alias=True, exclude_none=True)

        # Each schema: the option, else the handler's types, else the file.
        assert (sent("notes::plain")["request_format"], sent("notes::plain")["response_format"]) == (request, response)
        assert sent("notes::typed")["request_format"]["type"] == "integer"
        assert sent("notes::typed")["response_format"]["type"] == "string"
        assert sent("notes::given")["request_format"] == {"type": "string"}
        assert sent("notes::given")["response_format"] == {"type": "null"}
        # A `null` in the file gives no schema.
        assert "request_format" not in sent("notes::null")
        assert "response_format" not in sent("notes::null")
    finally:
        client.shutdown()
