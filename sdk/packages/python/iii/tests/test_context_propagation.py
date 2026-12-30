"""Tests for W3C traceparent propagation through _handle_invoke."""

import importlib
from unittest.mock import AsyncMock, patch

import pytest

import iii.iii as iii_module
from iii.iii import III
from iii.iii_constants import InitOptions
from iii_helpers.observability import OtelConfig, init_otel, shutdown_otel


@pytest.fixture(autouse=True)
def otel_setup(monkeypatch):
    # Prevent auto-connect from actually connecting
    async def fake_do_connect(self):
        return None

    monkeypatch.setattr(iii_module.III, "_do_connect", fake_do_connect)

    # Telemetry starts with the client's loop and would otherwise dial III_URL or
    # the default engine port; port 1 refuses the connection.
    init_otel(OtelConfig(enabled=True, engine_ws_url="ws://127.0.0.1:1"))
    yield
    shutdown_otel()
    # Reset all OTel global singletons so tests don't bleed state
    for module in ("opentelemetry.logs._internal", "opentelemetry._logs._internal"):
        try:
            _li = importlib.import_module(module)
            _li._LOGGER_PROVIDER = None
            _li._LOGGER_PROVIDER_SET_ONCE._done = False
        except Exception:
            pass
    try:
        import opentelemetry.trace._internal as _ti

        _ti._TRACER_PROVIDER = None
        _ti._TRACER_PROVIDER_SET_ONCE._done = False
    except Exception:
        pass
    try:
        import opentelemetry.metrics._internal as _mi

        _mi._METER_PROVIDER = None
        _mi._METER_PROVIDER_SET_ONCE._done = False
    except Exception:
        pass


def test_handle_invoke_restores_trace_context_from_traceparent():
    """Handler should run inside the parent OTel context extracted from traceparent."""
    from opentelemetry import trace

    captured_trace_id: list[int] = []

    async def handler(data):
        span = trace.get_current_span()
        ctx = span.get_span_context()
        if ctx.is_valid:
            captured_trace_id.append(ctx.trace_id)
        return {"ok": True}

    client = III(address="ws://localhost:9999", options=InitOptions(worker_name="test"))
    client.register_function("test::fn", handler)

    # Real W3C traceparent: trace_id = 4bf92f3577b34da6a3ce929d0e0e4736
    fake_traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"

    # Use a non-None invocation_id with mocked _send so _invoke_with_otel_context is awaited
    with patch.object(client, "_send", new_callable=AsyncMock):
        client._run_on_loop(
            client._handle_invoke(
                invocation_id="test-invocation-id",
                path="test::fn",
                data={},
                traceparent=fake_traceparent,
            )
        )

    expected_trace_id = 0x4BF92F3577B34DA6A3CE929D0E0E4736
    assert captured_trace_id, "handler did not capture an active span"
    assert captured_trace_id[0] == expected_trace_id

    client.shutdown()


def test_handle_invoke_without_traceparent_runs_normally():
    """Handler should run fine when no traceparent is provided."""
    called: list[bool] = []

    async def handler(data):
        called.append(True)
        return {"ok": True}

    client = III(address="ws://localhost:9999", options=InitOptions(worker_name="test"))
    client.register_function("test::fn", handler)

    with patch.object(client, "_send", new_callable=AsyncMock):
        client._run_on_loop(
            client._handle_invoke(
                invocation_id="test-invocation-id",
                path="test::fn",
                data={},
                traceparent=None,
            )
        )

    assert called

    client.shutdown()
