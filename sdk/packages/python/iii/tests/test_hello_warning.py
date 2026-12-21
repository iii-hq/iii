import asyncio
import logging
from unittest.mock import AsyncMock

import pytest
from test_json_size import client

import iii.iii as iii_module


async def connect(sdk) -> None:
    sdk._worker_id = None
    sdk._reconnect_attempt = 0
    sdk._set_connection_state = lambda state: None
    sdk._register_worker_metadata = AsyncMock()
    sdk._receive_loop = AsyncMock()
    await sdk._on_connected(sdk._ws, {})


@pytest.mark.asyncio
async def test_warns_when_the_engine_hello_does_not_arrive(monkeypatch, caplog):
    monkeypatch.setattr(iii_module, "_HELLO_WARN_AFTER_S", 0.05)
    sdk = client()
    with caplog.at_level(logging.WARNING, logger="iii.iii"):
        await connect(sdk)
        await asyncio.sleep(0.15)
    assert "sent no WorkerRegistered" in caplog.text


@pytest.mark.asyncio
async def test_no_warning_when_the_engine_hello_arrives(monkeypatch, caplog):
    monkeypatch.setattr(iii_module, "_HELLO_WARN_AFTER_S", 0.05)
    sdk = client()
    with caplog.at_level(logging.WARNING, logger="iii.iii"):
        await connect(sdk)
        sdk._registered_on_connection = True
        await asyncio.sleep(0.15)
    assert "sent no WorkerRegistered" not in caplog.text
