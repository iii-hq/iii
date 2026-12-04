"""The ``interface.json`` of the worker (Earned Effects, prototype).

The boundary test writes the file. It has what each function of the worker
does, the grade of the function, and the laws that its author states. The SDK
reads the file one time, and sends that list with the registration of each
function. The worker writes no code for this.
"""

from __future__ import annotations

import functools
import json
import logging
import os
import sys
from pathlib import Path
from typing import Any

#: The path of the file. Without this variable, the file is ``interface.json``
#: in the folder of the program.
INTERFACE_ENV = "III_INTERFACE"

log = logging.getLogger("iii.interface")


def _path() -> Path | None:
    named = os.environ.get(INTERFACE_ENV)
    if named is not None:
        return Path(named) if named else None
    # `python -c` and an interactive session have no file of the program.
    program = getattr(sys.modules.get("__main__"), "__file__", None)
    return Path(program).absolute().parent / "interface.json" if program else None


def read_interface(text: str | bytes) -> dict[str, dict[str, Any]]:
    """The list of each function in the text of an ``interface.json``:
    ``{function id: {"list", "grade", "laws"}}``.

    The list has the effects of the code of the function. The file also has a
    copy of what each called function does (``by``): the engine has that from
    the called function, so the copy stays out. A function with no ``effects``
    is not known, and it gets no list.
    """
    file = json.loads(text)
    functions = file.get("functions") if isinstance(file, dict) else None
    if not isinstance(functions, list):
        raise ValueError("the file has no `functions` list")
    out: dict[str, dict[str, Any]] = {}
    for entry in functions:
        if not isinstance(entry, dict):
            continue
        function_id, effects = entry.get("id"), entry.get("effects")
        if not isinstance(function_id, str) or not isinstance(effects, list):
            continue
        out[function_id] = {
            "list": [effect for effect in effects if not (isinstance(effect, dict) and "by" in effect)],
            "grade": entry.get("grade"),
            "laws": entry.get("laws"),
        }
    return out


@functools.cache
def _functions() -> dict[str, dict[str, Any]]:
    path = _path()
    if path is None:
        return {}
    try:
        text = path.read_bytes()
    except OSError:
        # No file: the worker registers its functions with no list, as before.
        return {}
    try:
        return read_interface(text)
    except ValueError as error:
        log.warning("effects: %s is not a valid interface; the functions register with no list: %s", path, error)
        return {}


def listed_effects(function_id: str) -> dict[str, Any] | None:
    """What the file says about a function. ``None``: there is no file, or the file does not know the function."""
    return _functions().get(function_id)


def forget_interface() -> None:
    """Forget the file, so the next registration reads it again. For tests."""
    _functions.cache_clear()
