"""Tests for OTel-bridge behavior of Logger."""

import importlib
import logging
from unittest.mock import patch

import pytest


@pytest.fixture(autouse=True)
def reset_otel():
    from iii_helpers.observability import shutdown_otel

    yield
    shutdown_otel()
    # Reset all OTel global singletons so tests don't bleed state
    # OpenTelemetry 1.46 moved `_logs` to `logs`.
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


def _setup_in_memory_log_provider():
    from opentelemetry import _logs
    from opentelemetry.sdk._logs import LoggerProvider as SdkLoggerProvider
    from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter, SimpleLogRecordProcessor

    log_exporter = InMemoryLogRecordExporter()
    lp = SdkLoggerProvider()
    lp.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))
    _logs.set_logger_provider(lp)
    return log_exporter


def test_logger_emits_otel_record_when_initialized():
    """Logger.info emits an OTel LogRecord with severity INFO when OTel is active."""
    from iii_helpers.observability import Logger, OtelConfig, init_otel

    log_exporter = _setup_in_memory_log_provider()
    init_otel(OtelConfig(enabled=True, logs_enabled=False))  # skip EngineLogExporter

    logger = Logger(service_name="fn1")
    logger.info("hello world", {"key": "val"})

    records = log_exporter.get_finished_logs()
    assert len(records) == 1
    assert records[0].log_record.body == "hello world"
    assert records[0].log_record.severity_text == "INFO"


def test_logger_emits_warn_severity():
    from opentelemetry._logs import SeverityNumber

    from iii_helpers.observability import Logger

    log_exporter = _setup_in_memory_log_provider()

    with patch("iii_helpers.observability.logger._is_initialized", return_value=True):
        logger = Logger()
        logger.warn("watch out")

    records = log_exporter.get_finished_logs()
    assert len(records) == 1
    assert records[0].log_record.severity_number == SeverityNumber.WARN


def test_logger_attaches_trace_context_from_active_span():
    """Logger attaches trace_id and span_id from the active OTel span."""
    from opentelemetry import trace
    from opentelemetry.sdk.trace import TracerProvider

    from iii_helpers.observability import Logger

    log_exporter = _setup_in_memory_log_provider()

    tracer_provider = TracerProvider()
    trace.set_tracer_provider(tracer_provider)
    tracer = tracer_provider.get_tracer("test")

    with patch("iii_helpers.observability.logger._is_initialized", return_value=True):
        with tracer.start_as_current_span("test-span") as span:
            logger = Logger(service_name="fn1")
            logger.info("inside span")

            span_ctx = span.get_span_context()

    records = log_exporter.get_finished_logs()
    assert len(records) == 1
    lr = records[0].log_record
    assert lr.trace_id == span_ctx.trace_id
    assert lr.span_id == span_ctx.span_id


def test_logger_no_trace_context_outside_span():
    """Logger emits zero trace_id/span_id when no active span."""
    from iii_helpers.observability import Logger

    log_exporter = _setup_in_memory_log_provider()

    with patch("iii_helpers.observability.logger._is_initialized", return_value=True):
        logger = Logger(service_name="fn1")
        logger.info("outside span")

    records = log_exporter.get_finished_logs()
    assert len(records) == 1
    lr = records[0].log_record
    assert lr.trace_id == 0
    assert lr.span_id == 0


def test_logger_sends_the_ids_it_was_given():
    """The ids of the constructor win over the active span."""
    from iii_helpers.observability import Logger

    log_exporter = _setup_in_memory_log_provider()

    with patch("iii_helpers.observability.logger._is_initialized", return_value=True):
        Logger(trace_id="0af7651916cd43dd8448eb211c80319c", span_id="b7ad6b7169203331").info("given")

    lr = log_exporter.get_finished_logs()[0].log_record
    assert format(lr.trace_id, "032x") == "0af7651916cd43dd8448eb211c80319c"
    assert format(lr.span_id, "016x") == "b7ad6b7169203331"


def test_logger_says_once_that_opentelemetry_took_no_line(caplog):
    """A line that OpenTelemetry refuses goes to Python logging, with one warning."""
    from iii_helpers.observability import Logger, logger
    from iii_helpers.observability._otel_logs import logs_api

    with (
        caplog.at_level(logging.INFO, logger="iii.logger"),
        patch.object(logger, "_is_initialized", return_value=True),
        patch.object(logger, "_emit_failed", set()),
        patch.object(logs_api(), "get_logger", side_effect=RuntimeError("no logs here")),
    ):
        Logger(service_name="fn1").info("first")
        Logger(service_name="fn1").info("second")

    lines = [record.getMessage() for record in caplog.records]
    assert len([line for line in lines if "no logs here" in line]) == 1
    assert [line for line in lines if line.startswith("[fn1]")] == ["[fn1] first", "[fn1] second"]
