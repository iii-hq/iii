"""The `effects` of a registration (iii fx) travel only when the SDK sets them."""

from iii.iii_types import RegisterFunctionMessage


def test_effects_travel_only_when_set() -> None:
    plain = RegisterFunctionMessage(id="notes::save")
    assert "effects" not in plain.model_dump(by_alias=True, exclude_none=True)

    effects = {"list": [{"kind": "write", "name": "notes:Notes"}], "grade": "confirmed", "laws": ["idempotent"]}
    sent = RegisterFunctionMessage(id="notes::save", effects=effects).model_dump(by_alias=True, exclude_none=True)
    assert sent["effects"] == effects
    assert sent["type"] == "registerfunction"
