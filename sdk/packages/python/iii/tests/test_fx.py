"""Tests of `iii.fx`: the effect types do nothing at run time, and mypy checks them."""

from __future__ import annotations

import re
import textwrap
from pathlib import Path
from typing import Literal

import pytest
from mypy import api as mypy_api

from iii.fx import (
    Call,
    Commutative,
    Config,
    Connect,
    Delete,
    Deterministic,
    Env,
    File,
    Fixed,
    Folder,
    Function,
    Get,
    Host,
    Idempotent,
    Memory,
    Post,
    Read,
    Table,
    Throws,
    Write,
    fx,
)


class Pg(Host):
    address = Fixed("pg.internal", 5432)


class Feed(Host):
    address = Env("FEED_URL")


class Redis(Host):
    address = Config("adapter.config.redis_url", default="redis://localhost:6379")


class Orders(Table):
    store = Pg
    name = "orders"


class Notes(Memory):
    name = "notes"


class Drafts(Folder):
    path = "data/drafts"


class Store(Folder):
    path = Config("adapter.config.file_path", default="data/state")


class Pulled(File):
    path = Env("PULLED_FILE", default="pulled.json")


class Save(Function):
    id = "notes::save"


def test_fx_returns_the_value() -> None:
    entries: list[str] = []
    assert fx[Write[Notes]](entries) is entries
    assert fx[Read[Orders]]("a") == "a"
    assert fx[Delete[Drafts]](None) is None
    assert fx[Write[Store]](1) == 1
    assert fx[Read[Pulled]](2) == 2
    assert fx[Get[Feed]](3) == 3
    assert fx[Post[Pg]](4) == 4
    assert fx[Connect[Redis]](5) == 5
    assert fx[Call[Save]](6) == 6


def test_a_law_goes_on_any_value() -> None:
    def handler(x: int) -> int:
        return x + 1

    same = fx[Deterministic](fx[Commutative](fx[Idempotent](fx[Throws[Literal["SOLD_OUT"]]](handler))))
    assert same is handler


def test_the_places_keep_the_key_and_the_default() -> None:
    assert Orders.store.address == Fixed(host="pg.internal", port=5432)
    assert Feed.address == Env(key="FEED_URL", default=None)
    assert Redis.address == Config(key="adapter.config.redis_url", default="redis://localhost:6379")
    assert Pulled.path == Env(key="PULLED_FILE", default="pulled.json")
    assert Drafts.path == "data/drafts"
    assert Save.id == "notes::save"


def test_a_place_cannot_change() -> None:
    with pytest.raises(AttributeError):
        Store.path.key = "other"  # type: ignore[misc]


_PLACES = """
from iii.fx import (
    Config, Env, Fixed, Folder, Function, Host, Idempotent, Memory, Read, Table, Throws, Write, Call, Get, fx,
)
from typing import Literal

class Pg(Host):
    address = Fixed("pg.internal", 5432)

class Orders(Table):
    store = Pg
    name = "orders"

class Notes(Memory):
    name = "notes"

class Save(Function):
    id = "notes::save"
"""


def _mypy(tmp_path: Path, body: str) -> tuple[str, int]:
    source = tmp_path / "use_fx.py"
    source.write_text(_PLACES + textwrap.dedent(body))
    stdout, _, status = mypy_api.run(
        ["--strict", "--no-incremental", "--python-version", "3.10", "--show-error-codes", str(source)]
    )
    return stdout, status


def test_mypy_accepts_the_effects_and_keeps_the_value_type(tmp_path: Path) -> None:
    out, status = _mypy(
        tmp_path,
        """
        kept: int = fx[Write[Notes]](1)
        rows: list[str] = fx[Read[Orders]](["a"])
        fx[Call[Save]](None)
        fx[Get[Pg]](None)
        fx[Idempotent](print)
        fx[Throws[Literal["SOLD_OUT", "NOT_FOUND"]]](print)
        """,
    )
    assert status == 0, out


# Each wrong line, and the mypy error code it must give.
_WRONG = [
    # A host is not a resource, and a resource is not a host.
    ("fx[Write[Pg]](1)", "type-var"),
    ("fx[Get[Notes]](1)", "type-var"),
    # Only an effect or a law goes in `fx[...]`.
    ("fx[int](1)", "index"),
    # The value keeps its own type.
    ("s: str = fx[Write[Notes]](1)", "assignment"),
    # A path is a string, an Env or a Config, and a key is a string.
    ("class Bad(Folder):\n    path = 3", "assignment"),
    ("class BadKey(Host):\n    address = Config(key=4)", "arg-type"),
]


def test_mypy_refuses_a_wrong_type(tmp_path: Path) -> None:
    first = _PLACES.count("\n") + 1
    expected: dict[int, str] = {}
    body = ""
    for line, code in _WRONG:
        # The error is on the last line of the case.
        expected[first + body.count("\n") + line.count("\n")] = code
        body += line + "\n"

    out, status = _mypy(tmp_path, body)
    assert status == 1, out
    found = {
        int(match.group(1)): match.group(2) for match in re.finditer(r":(\d+): error: .*\[([a-z-]+)\]$", out, re.M)
    }
    assert found == expected, out
