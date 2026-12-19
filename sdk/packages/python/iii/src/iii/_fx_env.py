"""Validate worker FX before sending it in ``engine::workers::register``.

The cases that every SDK runs: ``sdk/fixtures/fx/iii-fx-cases.json``.
"""

from __future__ import annotations

import json
import re
from copy import deepcopy
from typing import Any, Callable, NoReturn, TypedDict, cast

from .iii_constants import FxFunctionBound, FxInlineBound, FxTier

FX_ENV = "III_FX"
BOUND_UNSET: Any = object()

# Policy tiers can demand higher grades, but cannot award them as a ceiling.
_CEILING_GRADES = ("unknown", "self-declared", "declared", "confirmed")
_TIER_GRADES = (*_CEILING_GRADES[1:], "enforced", "proven")
# The policy engine uses the same ASCII syntax for worker and tier names.
_NAME = re.compile(r"[a-z0-9][a-z0-9_.-]*")
_SURROGATE = re.compile(r"[\ud800-\udfff]")
_CONNECTION_KEY = re.compile(r"[A-Za-z0-9_.-]+")
_FUNCTION_ID = re.compile(r"[A-Za-z0-9_-]+(?:::[A-Za-z0-9_-]+)+")


class WorkerFx(TypedDict, total=False):
    ceiling: str
    tiers: list[FxTier]


def _no_constant(name: str) -> NoReturn:
    # ``json`` takes NaN and Infinity; JSON does not.
    raise ValueError(f"{name} is not a JSON value")


def _json(value: Any) -> str:
    try:
        return json.dumps(value, separators=(",", ":"), ensure_ascii=False)
    except RecursionError:
        # json.loads took it, but it is too deep to show again.
        return f"a {type(value).__name__} nested too deep to show"


def _effect_selector(value: str) -> bool:
    left, sep, right = value.partition(":")
    if sep:
        # json.loads accepts lone surrogates, which the engine cannot decode.
        return bool(left and right and ":" not in right and _SURROGATE.search(value) is None)
    return _NAME.fullmatch(value) is not None


def _connection(value: str) -> bool:
    name, _, key = value.partition(":")
    return _NAME.fullmatch(name) is not None and _CONNECTION_KEY.fullmatch(key) is not None


def _validate_grant(value: object, path: str, valid: Callable[[str], object]) -> None:
    if isinstance(value, str) and value == "all":
        return
    if not isinstance(value, list):
        raise ValueError(f'{path} must be "all" or an array')
    seen: set[str] = set()
    for index, entry in enumerate(value):
        if not isinstance(entry, str) or not valid(entry):
            raise ValueError(f"{path}[{index}] is not a valid entry")
        if entry in seen:
            raise ValueError(f"{path}[{index}] duplicates {entry!r}")
        seen.add(entry)


def _validate_policy(policy: dict[str, Any], path: str) -> None:
    grade = policy["grade"]
    if not isinstance(grade, str) or grade not in _TIER_GRADES:
        raise ValueError(f'{path} "grade" must be one of {", ".join(_TIER_GRADES)}')
    effects = policy["effects"]
    if not isinstance(effects, dict):
        raise ValueError(f'{path} "effects" must be an object')
    for key, grant in effects.items():
        effect = f'{path} "effects" {key!r}'
        if key in ("read", "write", "delete"):
            _validate_grant(grant, effect, _effect_selector)
        elif key == "connects":
            _validate_grant(grant, effect, _connection)
        elif key == "io":
            if grant is not True:
                raise ValueError(f"{effect} must be true or absent")
        else:
            raise ValueError(f'{path} "effects" has an unknown key {key!r}')
    if "unknown" in policy:
        _validate_grant(policy["unknown"], f'{path} "unknown"', _FUNCTION_ID.fullmatch)


def parse_function_bound(value: object) -> FxFunctionBound:
    """Snapshot a strict inline policy or a tier name resolved by the engine."""
    if isinstance(value, str) and _NAME.fullmatch(value) is not None:
        return value
    required = {"grade", "effects"}
    if not isinstance(value, dict) or not required <= value.keys() <= required | {"unknown"}:
        raise ValueError('bound must be a tier name or an object with "grade", "effects" and optionally "unknown"')
    _validate_policy(value, "bound")
    return deepcopy(cast(FxInlineBound, value))


def _parse_tiers(value: object, path: str) -> list[FxTier]:
    if not isinstance(value, list) or not value:
        raise ValueError(f"{path} must be a nonempty array")
    names: set[str] = set()
    required = {"name", "grade", "effects"}
    for index, tier in enumerate(value):
        item = f"{path}[{index}]"
        if not isinstance(tier, dict) or not required <= tier.keys() <= required | {"unknown"}:
            raise ValueError(f'{item} must contain "name", "grade", "effects" and optionally "unknown"')
        name = tier["name"]
        if not isinstance(name, str) or _NAME.fullmatch(name) is None:
            raise ValueError(f'{item} "name" must match {_NAME.pattern}')
        if name in names:
            raise ValueError(f'{item} has a duplicate "name": {name!r}')
        names.add(name)
        _validate_policy(tier, item)
    return deepcopy(cast(list[FxTier], value))


def parse_fx_option(option: object) -> list[FxTier] | None:
    """Validate and snapshot programmatic tiers, even if the env will override them."""
    if option is None:
        return None
    if not isinstance(option, dict) or option.keys() != {"tiers"}:
        raise ValueError('InitOptions.fx must be an object containing only "tiers"')
    return _parse_tiers(option["tiers"], 'InitOptions.fx "tiers"')


def parse_fx_env(env: str | None) -> WorkerFx | None:
    """Parse ``III_FX`` once at startup. Unset or exactly empty means absent."""
    if env is None or env == "":
        return None
    try:
        value = json.loads(env, parse_constant=_no_constant)
    except (ValueError, RecursionError) as error:
        raise ValueError(f"{FX_ENV} is not valid JSON: {error}") from None
    if not isinstance(value, dict):
        raise ValueError(f'{FX_ENV} must be a JSON object such as {{"ceiling":"confirmed"}}, not {_json(value)}')
    unknown = sorted(value.keys() - {"ceiling", "tiers"})
    if unknown:
        raise ValueError(f'{FX_ENV} has an unknown key {_json(unknown[0])}: only "ceiling" and "tiers" are allowed')
    if not value:
        raise ValueError(f'{FX_ENV} must contain "ceiling" or "tiers"')
    fx: WorkerFx = {}
    if "ceiling" in value:
        ceiling = value["ceiling"]
        if not isinstance(ceiling, str) or ceiling not in _CEILING_GRADES:
            raise ValueError(f'{FX_ENV} "ceiling" must be one of {", ".join(_CEILING_GRADES)}, not {_json(ceiling)}')
        fx["ceiling"] = ceiling
    if "tiers" in value:
        fx["tiers"] = _parse_tiers(value["tiers"], f'{FX_ENV} "tiers"')
    return fx
