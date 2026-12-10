"""``@fn`` against a real engine (``III_URL``): a definition made before the
client registers with its inferred id and its schemas, and answers a call."""

from __future__ import annotations

import uuid
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest
from observe_e2e_utils import wait_for
from pydantic import BaseModel

import iii._fn as fn_module
import iii.invocation_context as invocation_context
from iii import fn
from iii._interface import INTERFACE_ENV
from iii.iii import III


class Order(BaseModel):
    sku: str
    qty: int


class Receipt(BaseModel):
    total: int


@pytest.fixture(autouse=True)
def own_definitions(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(fn_module, "_DEFINITIONS", [])
    monkeypatch.setattr(invocation_context, "_CLIENTS", [])
    monkeypatch.setenv(INTERFACE_ENV, "")


def test_a_definition_registers_with_the_engine_and_answers(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, worker: Callable[..., III]
) -> None:
    name = f"py-fn-{uuid.uuid4().hex[:8]}"
    (tmp_path / "iii.worker.yaml").write_text(f"name: {name}\n")
    monkeypatch.setattr(fn_module, "_entry_folder", lambda: tmp_path)

    @fn(description="Price an order")
    async def price(order: Order) -> Receipt:
        return Receipt(total=order.qty * 3)

    client = worker("fn")
    function_id = f"{name}::price"

    def info() -> dict[str, Any] | None:
        try:
            detail = client.call({"function_id": "engine::functions::info", "payload": {"function_id": function_id}})
        except Exception:
            return None  # not registered yet
        return detail if isinstance(detail, dict) and detail.get("function_id") == function_id else None

    detail = wait_for(info, f"{function_id} in the engine")
    assert detail["description"] == "Price an order"
    assert detail["request_schema"]["title"] == "Order"
    assert detail["response_schema"]["title"] == "Receipt"

    result = client.call(
        {"function_id": function_id, "payload": {"sku": "a", "qty": 2}, "dispatch": "remote", "timeout_ms": 10_000}
    )
    assert result == {"total": 6}
