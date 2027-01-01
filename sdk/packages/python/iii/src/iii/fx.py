"""Effect types: what a function does outside its own process.

An author puts a type on each operation that touches the outside world, on the
line of that operation. The laws and the errors of a function go on the statement
that registers it::

    from typing import Literal
    from iii.fx import Config, Folder, Idempotent, Throws, Write, fx

    class Store(Folder):
        path = Config("adapter.config.file_path", default="data/state")

    fx[Write[Store]](store.set(key, value))
    fx[Idempotent](fx[Throws[Literal["NO_SCOPE"]]](iii.register_function("state::set", set_value)))

`fx[E](value)` returns `value` as it is. A type checker (mypy, pyright) checks
`E`, and `fx::check` reads the line.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any, ClassVar, Generic, TypeAlias, TypeVar

__all__ = [
    "Address",
    "Call",
    "Commutative",
    "Config",
    "Connect",
    "Delete",
    "Deterministic",
    "Effect",
    "Env",
    "File",
    "Fixed",
    "Folder",
    "Function",
    "Get",
    "Host",
    "Idempotent",
    "Law",
    "Location",
    "Memory",
    "Post",
    "Read",
    "Resource",
    "Table",
    "Throws",
    "Write",
    "fx",
]


@dataclass(frozen=True)
class Fixed:
    """A host and a port that do not change."""

    host: str
    port: int


@dataclass(frozen=True)
class Env:
    """An environment variable of the worker. The type has the key, never the value.

    Attributes:
        key: The name of the variable.
        default: The value that the worker uses when the variable does not exist.
    """

    key: str
    default: str | None = None


@dataclass(frozen=True)
class Config:
    """A key of the configuration of the worker, as `adapter.config.redis_url`.

    Attributes:
        key: The key, with dots between the parts.
        default: The value that the worker uses when the key does not exist.
    """

    key: str
    default: str | None = None


Address: TypeAlias = Fixed | Env | Config
"""Where the address of a host comes from. The value is always the whole address."""

Location: TypeAlias = str | Env | Config
"""Where the path of a folder or a file comes from: the path itself, an
environment variable, or a key of the configuration. The value is always the
whole path."""


class Host:
    """A host that the worker connects to. A subclass sets `address`."""

    address: ClassVar[Address]


class Resource:
    """What a function reads, writes or deletes."""


class Table(Resource):
    """A table of a store. A subclass sets `store`, the host of the database, and `name`."""

    store: ClassVar[type[Host]]
    name: ClassVar[str]


class Folder(Resource):
    """A folder. The function reads or writes the files in it. A subclass sets `path`."""

    path: ClassVar[Location]


class File(Resource):
    """One file. A subclass sets `path`."""

    path: ClassVar[Location]


class Memory(Resource):
    """Data that the worker keeps in its own memory. A subclass sets `name`."""

    name: ClassVar[str]


class Function:
    """A function of a worker, for a call that the check cannot read. A subclass sets `id`."""

    id: ClassVar[str]


R = TypeVar("R", bound=Resource)
H = TypeVar("H", bound=Host)
F = TypeVar("F", bound=Function)
C = TypeVar("C", bound=str)
T = TypeVar("T")


class Effect:
    """One of the effect types."""


class Read(Effect, Generic[R]):
    """Reads the resource `R`."""


class Write(Effect, Generic[R]):
    """Writes the resource `R`."""


class Delete(Effect, Generic[R]):
    """Deletes the resource `R`."""


class Get(Effect, Generic[H]):
    """An HTTP GET to the host `H`."""


class Post(Effect, Generic[H]):
    """An HTTP POST to the host `H`."""


class Connect(Effect, Generic[H]):
    """A connection with no HTTP to the host `H`: a database driver, SMTP, SFTP."""


class Call(Effect, Generic[F]):
    """A call to the function `F`, only when the check cannot read its id."""


# A law says what a function leaves when it is called again, or in another
# order. `fx::check` tests it with the cases of the function: it repeats the calls
# and compares.


class Law:
    """One of the laws."""


class Idempotent(Law):
    """Two calls with one payload leave what one call leaves."""


class Commutative(Law):
    """Two calls leave the same in any order."""


class Deterministic(Law):
    """One payload gives one result."""


class Throws(Generic[C]):
    """The errors of a function, by their codes: `Throws[Literal["NOT_FOUND", "SOLD_OUT"]]`.

    They are in the interface that its callers read, and a case of `fx::check` that ends
    with another one is an error."""


class _Same:
    def __call__(self, value: T, /) -> T:
        return value


_SAME = _Same()


class _Fx:
    """`fx[E](value)`: the operation that gives `value` has the effect `E`, or
    the registration has the law or the errors `E`. Returns `value` as it is."""

    def __getitem__(self, kind: type[Effect] | type[Law] | type[Throws[Any]], /) -> _Same:
        return _SAME


fx = _Fx()
