"""iii fx: the ceiling that iii compose gives the worker.

Compose sets ``III_FX`` for each worker that it starts: a JSON object such as
``{"ceiling":"self-declared"}``. The SDK reads it once, when the worker starts,
and sends it as ``fx`` in ``engine::workers::register``. The engine then counts
no grade of the worker's functions above the ceiling. Not set or empty: no
``fx``. Any other value stops the worker at the start.

The cases that every SDK runs: ``sdk/fixtures/fx/iii-fx-cases.json``.
"""

from __future__ import annotations

import json
from typing import Any

FX_ENV = "III_FX"
"""The variable. Compose sets it for each worker that it starts."""

GRADES = ("unknown", "self-declared", "declared", "confirmed")
"""The grades, from the lowest to the highest."""


def _no_constant(name: str) -> Any:
    # ``json`` takes NaN and Infinity; JSON does not.
    raise ValueError(f"{name} is not a JSON value")


def _json(value: Any) -> str:
    try:
        return json.dumps(value, separators=(",", ":"), ensure_ascii=False)
    except RecursionError:
        # json.loads took it, but it is too deep to show again.
        return f"a {type(value).__name__} nested too deep to show"


def parse_fx_env(env: str | None) -> dict[str, str] | None:
    """The ``fx`` of ``engine::workers::register`` from the value of ``III_FX``.

    ``None`` or empty: not set, no ``fx``.

    Raises:
        ValueError: when the value is not a JSON object with only a ``ceiling``
            that is a grade.
    """
    if env is None or env == "":
        return None
    try:
        value = json.loads(env, parse_constant=_no_constant)
    except (ValueError, RecursionError) as error:
        raise ValueError(f"{FX_ENV} is not valid JSON: {error}") from None
    if not isinstance(value, dict):
        raise ValueError(f'{FX_ENV} must be a JSON object such as {{"ceiling":"confirmed"}}, not {_json(value)}')
    unknown = sorted(key for key in value if key != "ceiling")
    if unknown:
        raise ValueError(f'{FX_ENV} has an unknown key {_json(unknown[0])}: the only key is "ceiling"')
    if "ceiling" not in value:
        raise ValueError(f'{FX_ENV} has no "ceiling": give one of {", ".join(GRADES)}')
    ceiling = value["ceiling"]
    if not isinstance(ceiling, str) or ceiling not in GRADES:
        raise ValueError(f'{FX_ENV} "ceiling" must be one of {", ".join(GRADES)}, not {_json(ceiling)}')
    return {"ceiling": ceiling}
