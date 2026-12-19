"""Worker identity is declared consistently on the upgrade and before replay."""

import asyncio
import json
import threading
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
                # Registrations wait for the engine's hello.
                hello = {"type": "workerregistered", "worker_id": "new" if reconnect else "old"}
                await ws.send(json.dumps({**hello, "reattach_token": "secret"}))
                registration = await frame()
                assert (registration["type"], registration["id"]) == ("registerfunction", "demo::fn")
                if not reconnect:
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
    sdk._policy_changed = asyncio.Event()
    sdk._publications = {}
    sdk._effective_functions = {}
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


@pytest.mark.asyncio
@pytest.mark.parametrize("from_async_loop", [False, True])
async def test_shutdown_awaits_initial_connection_cleanup(monkeypatch, from_async_loop):
    entered = threading.Event()
    close_finished = threading.Event()
    socket = AsyncMock()

    async def blocked_announcement(self, ws, metadata):
        entered.set()
        await asyncio.Future()

    async def close():
        await asyncio.sleep(0)
        close_finished.set()

    socket.close.side_effect = close
    monkeypatch.setattr(websockets, "connect", AsyncMock(return_value=socket))
    monkeypatch.setattr(III, "_register_worker_metadata", blocked_announcement)
    monkeypatch.setattr("iii_helpers.observability.telemetry.init_otel", lambda **kwargs: None)
    monkeypatch.setattr("iii_helpers.observability.telemetry.attach_event_loop", lambda loop: None)
    client = III("ws://engine.test")
    try:
        assert await asyncio.to_thread(entered.wait, 3)
        assert client._ws is None
        if from_async_loop:
            await asyncio.wait_for(client.shutdown_async(), 5)
        else:
            await asyncio.wait_for(asyncio.to_thread(client.shutdown), 5)
        assert close_finished.is_set()
        socket.close.assert_awaited_once()
        assert client._initial_connect_task.cancelled()
        await asyncio.to_thread(client._thread.join, 2)
        assert not client._thread.is_alive()
    finally:
        if client._thread.is_alive():
            client._loop.call_soon_threadsafe(client._loop.stop)
            await asyncio.to_thread(client._thread.join, 2)


@pytest.mark.asyncio
@pytest.mark.parametrize("reconnect", [False, True])
async def test_setup_write_recovers_terminal_rejection(monkeypatch, reconnect):
    from iii.errors import RegistrationRejectedError

    monkeypatch.setattr("iii_helpers.observability.telemetry.init_otel", lambda **kwargs: None)
    monkeypatch.setattr("iii_helpers.observability.telemetry.attach_event_loop", lambda loop: None)
    original = III._on_connected
    attempts = 0

    async def after_close(self, ws, metadata):
        # Let the actual websockets protocol buffer the final message and
        # finish closing before the SDK attempts its first write.
        await asyncio.wait_for(ws.wait_closed(), 5)
        await original(self, ws, metadata)

    monkeypatch.setattr(III, "_on_connected", after_close)

    async def handle(ws):
        nonlocal attempts
        attempts += 1
        if not reconnect or attempts > 1:
            await ws.send(json.dumps({"type": "workerregistered", "worker_id": "ignore"}))
            rejection = {"type": "registrationrejected", "code": "NAMESPACE_FORBIDDEN", "namespace": "private"}
            await ws.send(json.dumps(rejection))
        await ws.close()

    async with websockets.serve(handle, "127.0.0.1", 0) as server:
        client = III(
            f"ws://127.0.0.1:{server.sockets[0].getsockname()[1]}",
            InitOptions(reconnection_config=ReconnectionConfig(initial_delay_ms=1, max_retries=3)),
        )
        try:
            async def settled():
                await client._initial_connect_task
                if client._reconnect_task:
                    await client._reconnect_task

            await asyncio.wait_for(client._on_sdk_loop(settled()), 5)
            assert isinstance(client._fatal_error, RegistrationRejectedError)
            assert client._fatal_error.code == "NAMESPACE_FORBIDDEN"
            assert client._connection_state == "failed"
            assert client._worker_id is None
            assert client._ws is None
            assert attempts == (2 if reconnect else 1)
        finally:
            await asyncio.to_thread(client.shutdown)
