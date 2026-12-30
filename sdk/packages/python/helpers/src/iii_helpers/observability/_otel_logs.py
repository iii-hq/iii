"""The logs modules of OpenTelemetry: `logs` since version 1.46, `_logs` before it."""

from __future__ import annotations

import importlib
from functools import lru_cache
from typing import Any


def _module(new: str, old: str) -> Any:
    try:
        return importlib.import_module(new)
    except ModuleNotFoundError:
        return importlib.import_module(old)


@lru_cache(maxsize=None)
def logs_api() -> Any:
    return _module("opentelemetry.logs", "opentelemetry._logs")


@lru_cache(maxsize=None)
def logs_sdk() -> Any:
    return _module("opentelemetry.sdk.logs", "opentelemetry.sdk._logs")


@lru_cache(maxsize=None)
def logs_export() -> Any:
    return _module("opentelemetry.sdk.logs.export", "opentelemetry.sdk._logs.export")
