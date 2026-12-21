import httpx
import pytest
from iii_helpers.observability import execute_traced_request


@pytest.mark.asyncio
async def test_execute_traced_request_returns_response(httpx_mock):
    httpx_mock.add_response(url="https://example.com/api", text="ok", status_code=200)
    async with httpx.AsyncClient() as client:
        req = client.build_request("GET", "https://example.com/api")
        res = await execute_traced_request(client, req)
        assert res.status_code == 200
        assert res.text == "ok"


@pytest.mark.asyncio
async def test_execute_traced_request_records_error_status(httpx_mock):
    httpx_mock.add_response(url="https://example.com/api", text="bad", status_code=500)
    async with httpx.AsyncClient() as client:
        req = client.build_request("GET", "https://example.com/api")
        res = await execute_traced_request(client, req)
        assert res.status_code == 500


@pytest.mark.asyncio
async def test_execute_traced_request_sends_the_trace_context_but_never_the_baggage(httpx_mock):
    from opentelemetry import baggage, context, trace
    from opentelemetry.sdk.trace import TracerProvider

    if not isinstance(trace.get_tracer_provider(), TracerProvider):
        trace.set_tracer_provider(TracerProvider())
    httpx_mock.add_response(url="https://example.com/api", text="ok")
    httpx_mock.add_response(url="https://example.com/api", text="ok")
    token = context.attach(baggage.set_baggage("iii.tag.message", "a person's words"))
    try:
        async with httpx.AsyncClient() as client:
            await execute_traced_request(client, client.build_request("GET", "https://example.com/api"))
            chosen = client.build_request("GET", "https://example.com/api", headers={"baggage": "chosen=by-caller"})
            await execute_traced_request(client, chosen)
    finally:
        context.detach(token)

    plain, caller_set = httpx_mock.get_requests()
    assert plain.headers.get("traceparent", "").startswith("00-")
    assert "baggage" not in plain.headers
    # A baggage header the caller set on the request itself still goes out.
    assert caller_set.headers.get("baggage") == "chosen=by-caller"
