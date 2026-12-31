"""Runs the shared vectors in ``sdk/fixtures/trace-context``, which the Node,
Python, Rust and Go SDKs run: what a worker without a tracer forwards for an
incoming traceparent."""

import asyncio
import json
from pathlib import Path
from unittest.mock import AsyncMock, patch

import opentelemetry.trace as otel_trace
import pytest

import iii.iii as iii_module
from iii.iii import III
from iii.iii_constants import InitOptions

VECTORS = Path(__file__).resolve().parents[4] / "fixtures" / "trace-context" / "traceparent.json"
CASES = json.loads(VECTORS.read_text())["cases"]


@pytest.mark.parametrize("case", CASES, ids=[case["note"] for case in CASES])
def test_forwards_the_shared_vectors_without_a_tracer(case, monkeypatch):
    async def fake_do_connect(self):
        return None

    monkeypatch.setattr(iii_module.III, "_do_connect", fake_do_connect)
    monkeypatch.setenv("OTEL_ENABLED", "false")
    # Another test may have installed a tracer provider.
    monkeypatch.setattr(otel_trace, "get_tracer", otel_trace.NoOpTracerProvider().get_tracer)
    client = III(address="ws://localhost:9999", options=InitOptions(worker_name="test"))
    forwarded = []

    async def handler(data):
        await asyncio.sleep(0)
        forwarded.append(client._inject_traceparent())

    client.register_function("test::fn", handler)
    try:
        with patch.object(client, "_send", new_callable=AsyncMock):
            client._run_on_loop(
                client._handle_invoke(invocation_id="test", path="test::fn", data={}, traceparent=case["traceparent"])
            )
    finally:
        client.shutdown()

    assert forwarded == [case["forward"]]
