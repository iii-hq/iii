"""iii fx: the ``interface.json`` of the worker.

The check writes the file: for each function, its effects, its grade and the
laws that its author states. The SDK reads it once, when the worker starts,
and sends each function's entry with its registration. The worker writes no
code for this.

The file is the one that ``III_INTERFACE`` names (empty: no file). Without the
variable, the SDK goes up from the folder of the program and stops at the
first folder with ``interface.json`` or ``iii.worker.yaml``.

The ``request`` and ``response`` of an entry are the schemas of a registration
that has none from its options or its handler's types.
"""

from __future__ import annotations

import json
import math
import os
import sys
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import Any, NoReturn, TypeAlias

#: The path of the file. Compose sets it for each worker that it starts.
INTERFACE_ENV = "III_INTERFACE"
_INTERFACE_FILE = "interface.json"
#: The manifest of a worker.
WORKER_FILE = "iii.worker.yaml"


@dataclass(frozen=True)
class Located:
    """Where the file of the worker is.

    ``path`` is ``None`` when there is no file: the functions register
    without effects, with no warning. ``named`` says that ``III_INTERFACE``
    names the file, so it must exist.
    """

    path: Path | None
    named: bool = False


def locate(env: str | None, program_dir: Path | None) -> Located:
    """Finds the file. ``env`` is the value of ``III_INTERFACE`` (``None``: not set)."""
    if env == "":
        return Located(None)
    if env is not None:
        return Located(Path(env), named=True)
    folder = program_dir
    while folder is not None:
        file = folder / _INTERFACE_FILE
        if file.is_file():
            return Located(file)
        # The folder of a worker: the file of another project is never taken.
        if (folder / WORKER_FILE).is_file():
            return Located(None)
        folder = folder.parent if folder.parent != folder else None
    return Located(None)


def _program_dir() -> Path | None:
    """The folder of the running program (the main script), with links resolved."""
    main = sys.argv[0] if sys.argv else ""
    if not main or main == "-c":
        return None
    return Path(main).resolve().parent


def _out_of_range(text: str) -> NoReturn:
    raise ValueError(f"the number {text[:20]} is out of range")


def _float(text: str) -> float:
    # The engine cannot read a number that a double does not hold.
    value = float(text)
    if math.isinf(value):
        _out_of_range(text)
    return value


def _int(text: str) -> int:
    value = int(text)
    try:
        float(value)
    except OverflowError:
        _out_of_range(text)
    return value


def _not_json(name: str) -> NoReturn:
    raise ValueError(f"{name} is not JSON")


#: The ``request`` and ``response`` schemas of an entry (``None``: none).
Schemas: TypeAlias = tuple[dict[str, Any] | None, dict[str, Any] | None]


def _schema(value: Any) -> dict[str, Any] | None:
    # An object is a schema; `null` and any other value give none.
    return value if isinstance(value, dict) else None


def _parse(text: str) -> tuple[dict[str, dict[str, Any]], dict[str, Schemas]]:
    """The entry of each function as the engine reads it: ``{list, grade, laws, earned_by,
    throws}``, and the ``request`` and ``response`` schemas of each function.

    The SDK checks only the file; the engine checks each entry.
    """
    file = json.loads(text, parse_float=_float, parse_int=_int, parse_constant=_not_json)
    entries = file.get("functions") if isinstance(file, dict) else None
    if not isinstance(entries, list):
        raise ValueError("the file has no `functions` list")
    functions: dict[str, dict[str, Any]] = {}
    schemas: dict[str, Schemas] = {}
    for index, entry in enumerate(entries):
        fields = entry if isinstance(entry, dict) else {}
        function_id = fields.get("id")
        if not isinstance(function_id, str) or not function_id:
            raise ValueError(f"functions[{index}] has no `id`")
        # A bad git merge can leave two entries of one function.
        if function_id in functions:
            raise ValueError(f"functions[{index}] repeats the id `{function_id}`")
        functions[function_id] = {
            "list": fields.get("effects"),
            "grade": fields.get("grade"),
            "laws": fields.get("laws"),
        }
        # What a tool did to know the effects. The engine gives the grade for it.
        if fields.get("earned_by") is not None:
            functions[function_id]["earned_by"] = fields["earned_by"]
        # The codes of the errors that the function ends with.
        if fields.get("throws") is not None:
            functions[function_id]["throws"] = fields["throws"]
        schemas[function_id] = (_schema(fields.get("request")), _schema(fields.get("response")))
    return functions, schemas


class Interface:
    """The entries of the file, by function id, read once."""

    def __init__(
        self,
        functions: dict[str, dict[str, Any]] | None = None,
        schemas: dict[str, Schemas] | None = None,
    ) -> None:
        # ``None``: no file, or an invalid one.
        self._functions = functions
        self._schemas = schemas or {}
        # The ids that already warned that they are not in the file.
        self._warned: set[str] = set()
        self._lock = threading.Lock()

    @classmethod
    def from_env(cls) -> tuple[Interface, str | None]:
        """Reads the file of this process. The text is a warning to log."""
        return cls.load(locate(os.environ.get(INTERFACE_ENV), _program_dir()))

    @classmethod
    def load(cls, located: Located) -> tuple[Interface, str | None]:
        """Reads the file. An invalid file gives a warning, and no entries."""
        if located.path is None:
            return cls(), None
        try:
            try:
                text = located.path.read_text(encoding="utf-8")
            except FileNotFoundError:
                raise ValueError(f"{INTERFACE_ENV} names a file that does not exist") from None
            return cls(*_parse(text)), None
        # A file nested too deep is too deep for the parser.
        except (OSError, ValueError, RecursionError) as error:
            return cls(), (
                f"fx: {located.path} is not a valid interface ({error}); the functions register without effects"
            )

    def effects(self, function_id: str) -> tuple[dict[str, Any] | None, str | None]:
        """The ``effects`` of a registration of ``function_id``.

        The text is a warning to log: the function is not in the file. It
        comes once by id.
        """
        if self._functions is None:
            return None, None
        effects = self._functions.get(function_id)
        if effects is not None:
            return effects, None
        with self._lock:
            if function_id in self._warned:
                return None, None
            self._warned.add(function_id)
        return None, f"fx: {function_id} is not in interface.json; it registers without effects (unknown)"

    def schemas(self, function_id: str) -> Schemas:
        """The ``request`` and ``response`` of the entry of ``function_id``.

        ``(None, None)`` when the file has no such entry. No warning:
        :meth:`effects` gives it.
        """
        return self._schemas.get(function_id, (None, None))
