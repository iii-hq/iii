"""Worker identity is declared consistently on the upgrade and before replay."""

import asyncio
import json
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest
import websockets
from iii_helpers.observability import ReconnectionConfig

from iii.iii import III
from iii.iii_constants import InitOptions


@pytest.mark.asyncio
async def test_worker_upgrade_and_reconnect_order(monkeypatch):
    monkeypatch.setattr("iii_helpers.observability.telemetry.init_otel", lambda **kwargs: None)
    monkeypatch.setattr("iii_helpers.observability.telemetry.attach_event_loop", lambda loop: None)
    monkeypatch.setenv("III_NAMESPACE", "🿿")
    headers = {"X-III-Worker-Namespace": "spoof", "x-custom": "keep"}
    upgrades = asyncio.Queue()
    release = asyncio.Event()

    async def upgrade(ws, request):
        await upgrades.put(request)
        await release.wait()

    connections = asyncio.Queue()

    async def handle(ws):
        await connections.put(ws)
        await ws.wait_closed()

    async with websockets.serve(handle, "127.0.0.1", 0, process_request=upgrade) as server:
        port = server.sockets[0].getsockname()[1]
        client = III(
            f"ws://127.0.0.1:{port}/worker?keep=yes",
            InitOptions(headers=headers, reconnection_config=ReconnectionConfig(initial_delay_ms=1, jitter_factor=0)),
        )
        try:
            for reconnect in (False, True):
                request = await asyncio.wait_for(upgrades.get(), 5)
                assert request.path == "/worker?keep=yes"
                assert request.headers.get_all("x-iii-worker-namespace") == ([] if reconnect else ["8J-_vw"])
                assert request.headers["x-custom"] == "keep"
                if not reconnect:
                    # Change the environment during the upgrade: only the next connection should see it.
                    monkeypatch.delenv("III_NAMESPACE")
                    client.register_function("demo::fn", lambda data: data)
                    release.set()
                ws = await asyncio.wait_for(connections.get(), 5)

                async def frame():
                    return json.loads(await asyncio.wait_for(ws.recv(), 5))

                if reconnect:
                    assert await frame() == {
                        "type": "reattach",
                        "previous_worker_id": "old",
                        "reattach_token": "secret",
                    }
                announcement = await frame()
                assert announcement["function_id"] == "engine::workers::register"
                assert announcement["data"].get("namespace") == (None if reconnect else "🿿")
                registration = await frame()
                assert (registration["type"], registration["id"]) == ("registerfunction", "demo::fn")
                if not reconnect:
                    await ws.send(
                        json.dumps({"type": "workerregistered", "worker_id": "old", "reattach_token": "secret"})
                    )
                    await ws.close()
            assert headers == {"X-III-Worker-Namespace": "spoof", "x-custom": "keep"}
        finally:
            release.set()
            await asyncio.to_thread(client.shutdown)


@pytest.mark.asyncio
async def test_cancelled_metadata_write_closes_unpublished_socket(monkeypatch):
    started = asyncio.Event()
    socket = AsyncMock()
    sdk = III.__new__(III)
    sdk._address = "ws://engine.test"
    sdk._ws = None
    sdk._worker_id = None
    sdk._connection_epoch = 0
    sdk._observe_sent = set()
    sdk._options = SimpleNamespace(headers=None)
    sdk._get_worker_metadata = lambda: {"namespace": "orders"}
    monkeypatch.setattr(websockets, "connect", AsyncMock(return_value=socket))

    async def blocked_announcement(ws, metadata):
        assert ws is socket
        started.set()
        await asyncio.Future()

    sdk._register_worker_metadata = blocked_announcement
    attempt = asyncio.create_task(sdk._do_connect())
    await asyncio.wait_for(started.wait(), 2)
    assert sdk._ws is None
    attempt.cancel()
    with pytest.raises(asyncio.CancelledError):
        await attempt
    socket.close.assert_awaited_once()
