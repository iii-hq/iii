"""Tests for the public helpers submodule (mirrors Rust/Node helpers parity)."""

from __future__ import annotations

import asyncio
import inspect
import json
from types import SimpleNamespace
from typing import Any

import pytest

import iii.iii as iii_module
from iii import InitOptions
from iii.iii import III


class FakeWebSocket:
    def __init__(self) -> None:
        self.sent: list[dict[str, Any]] = []
        self.state = SimpleNamespace(name="OPEN")
        self._closed = asyncio.Event()

    async def send(self, payload: str) -> None:
        self.sent.append(json.loads(payload))

    async def close(self) -> None:
        self.state = SimpleNamespace(name="CLOSED")
        self._closed.set()

    def __aiter__(self) -> "FakeWebSocket":
        return self

    async def __anext__(self) -> Any:
        # Like a real socket: iteration blocks while open and ends on close.
        await self._closed.wait()
        raise StopAsyncIteration


def _patch_ws(monkeypatch: pytest.MonkeyPatch) -> FakeWebSocket:
    ws = FakeWebSocket()

    async def fake_connect(_: str, **kwargs: object) -> FakeWebSocket:
        return ws

    monkeypatch.setattr(iii_module.websockets, "connect", fake_connect)
    monkeypatch.setattr("iii_helpers.observability.telemetry.init_otel", lambda **kwargs: None)
    monkeypatch.setattr("iii_helpers.observability.telemetry.attach_event_loop", lambda loop: None)
    monkeypatch.setattr(iii_module.III, "_register_worker_metadata", lambda self, ws, metadata: asyncio.sleep(0))
    return ws


def test_helpers_module_exports_expected_names() -> None:
    from iii import helpers

    assert set(helpers.__all__) == {"create_stream"}
    assert hasattr(helpers, "create_stream")


def test_helpers_free_functions_take_iii_first() -> None:
    from iii import helpers

    sig = inspect.signature(helpers.create_stream)
    params = list(sig.parameters)
    assert params and params[0] == "iii", f"create_stream signature: {sig}"


def test_channel_helpers_are_removed_from_helpers() -> None:
    from iii import helpers

    for name in (
        "create_channel",
        "create_channel_async",
        "ChannelDirection",
        "ChannelItem",
        "extract_channel_refs",
        "is_channel_ref",
    ):
        assert not hasattr(helpers, name), f"iii.helpers still has {name}"


def test_is_channel_ref_works_via_protocol() -> None:
    from iii import protocol

    assert protocol.is_channel_ref({}) is False
    assert protocol.is_channel_ref(
        {"channel_id": "c", "access_key": "k", "direction": "read"}
    ) is True
    assert protocol.is_channel_ref(
        {"channel_id": "c", "access_key": "k", "direction": "garbage"}
    ) is False


def test_extract_channel_refs_walks_nested_structures() -> None:
    from iii import protocol

    assert protocol.extract_channel_refs({}) == []

    ref = {"channel_id": "c1", "access_key": "k1", "direction": "read"}
    refs = protocol.extract_channel_refs({"input": ref})
    assert len(refs) == 1
    path, channel_ref = refs[0]
    assert path == "input"
    assert channel_ref.channel_id == "c1"

    nested = protocol.extract_channel_refs(
        {"items": [{"writer": ref}, {"writer": ref}]}
    )
    assert {p for p, _ in nested} == {"items[0].writer", "items[1].writer"}


def test_channel_direction_string_values() -> None:
    from iii.protocol import ChannelDirection

    assert ChannelDirection.READ.value == "read"
    assert ChannelDirection.WRITE.value == "write"


def test_channel_item_constructors() -> None:
    from iii.protocol import ChannelItem

    text = ChannelItem.text_item("hi")
    assert text.is_text and not text.is_binary
    assert text.text == "hi"

    binary = ChannelItem.binary_item(b"\x00\x01")
    assert binary.is_binary and not binary.is_text
    assert binary.binary == b"\x00\x01"


def test_iii_no_longer_exposes_relocated_methods(monkeypatch: pytest.MonkeyPatch) -> None:
    _patch_ws(monkeypatch)
    client = III("ws://fake", InitOptions())

    try:
        for name in (
            "create_channel",
            "create_channel_async",
            "_helpers_create_channel",
            "_helpers_create_channel_async",
            "create_stream",
        ):
            assert not hasattr(client, name), f"client still has {name}"
    finally:
        client.shutdown()


def test_iii_client_protocol_no_longer_declares_relocated_methods() -> None:
    """The :class:`iii.IIIClient` Protocol must not declare the relocated methods."""
    from iii import IIIClient

    for name in (
        "create_channel",
        "create_channel_async",
        "create_stream",
    ):
        assert name not in IIIClient.__dict__, (
            f"IIIClient Protocol still declares {name}"
        )


def test_init_no_longer_exports_relocated_channel_items() -> None:
    import iii

    for name in (
        "extract_channel_refs",
        "is_channel_ref",
        "ChannelDirection",
        "ChannelItem",
        "Channel",
        "ChannelReader",
        "ChannelWriter",
        "StreamChannelRef",
    ):
        assert name not in iii.__all__, f"{name} still in iii.__all__"
        assert not hasattr(iii, name), f"iii still has {name}"

