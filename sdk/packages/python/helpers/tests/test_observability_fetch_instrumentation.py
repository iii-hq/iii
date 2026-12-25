"""The default urllib patch sends the trace context to outside hosts, never baggage."""

from __future__ import annotations

import http.server
import threading
import urllib.request
from collections.abc import Iterator

import pytest
from opentelemetry import baggage, context, trace
from opentelemetry.sdk.trace import TracerProvider

from iii_helpers.observability import telemetry


class _RecordingHandler(http.server.BaseHTTPRequestHandler):
    seen: list[dict[str, str]] = []

    def do_GET(self) -> None:  # noqa: N802
        self.seen.append({k.lower(): v for k, v in self.headers.items()})
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *args: object) -> None:
        pass


@pytest.fixture
def outside_host() -> Iterator[str]:
    _RecordingHandler.seen = []
    server = http.server.HTTPServer(("127.0.0.1", 0), _RecordingHandler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_port}"
    server.shutdown()


@pytest.fixture
def patched_urllib(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    provider = TracerProvider()
    monkeypatch.setattr(telemetry, "_get_tracer", lambda: provider.get_tracer("test"))
    original = urllib.request.OpenerDirector.open
    telemetry._enable_fetch_instrumentation()
    yield
    urllib.request.OpenerDirector.open = original  # type: ignore[method-assign]
    telemetry._fetch_patched = False


def test_urllib_sends_the_trace_context_but_never_the_baggage(outside_host: str, patched_urllib: None) -> None:
    token = context.attach(baggage.set_baggage("iii.tag.message", "a person's words"))
    try:
        with trace.get_tracer("test").start_as_current_span("turn"):
            urllib.request.urlopen(f"{outside_host}/items").read()
            request = urllib.request.Request(f"{outside_host}/items", headers={"baggage": "chosen=by-caller"})
            urllib.request.urlopen(request).read()
    finally:
        context.detach(token)

    plain, caller_set = _RecordingHandler.seen
    assert plain.get("traceparent", "").startswith("00-")
    assert "baggage" not in plain
    # A baggage header the caller set on the request itself still goes out.
    assert caller_set.get("baggage") == "chosen=by-caller"
