"""The effect types. In this demo each worker has a copy; the iii SDK would export them.

`fx[E](value)` returns the value as it is. The type E says what the operation
does. A type checker (pyright, mypy) checks E.
"""

from dataclasses import dataclass
from typing import Any, Generic, TypeVar


@dataclass(frozen=True)
class Fixed:
    """A host and a port that do not change."""

    host: str
    port: int


@dataclass(frozen=True)
class Env:
    """The env of the worker that has the address. The type has the key, not the value."""

    key: str


@dataclass(frozen=True)
class Config:
    """The key of the configuration of the worker that has the address, as `log_service.url`."""

    key: str


# Where the address of a host comes from.
Address = Fixed | Env | Config


class Host:
    """A host that the worker connects to. A subclass sets its address."""

    address: Address


class Resource:
    """What a function reads, writes or deletes."""


class Table(Resource):
    """A table of a store. `store` is the host of the database."""

    store: type[Host]
    name: str


class Folder(Resource):
    path: str


class File(Resource):
    path: str


class Memory(Resource):
    """Data that the worker keeps in its own memory."""

    name: str


class Function:
    """A function of a worker. Codegen can make these from the catalog."""

    id: str


R = TypeVar("R", bound=Resource)
H = TypeVar("H", bound=Host)
F = TypeVar("F", bound=Function)


class Effect:
    pass


class Read(Effect, Generic[R]):
    pass


class Write(Effect, Generic[R]):
    pass


class Delete(Effect, Generic[R]):
    pass


class Get(Effect, Generic[H]):
    pass


class Post(Effect, Generic[H]):
    pass


class Connect(Effect, Generic[H]):
    """A connection with no HTTP: a database driver, SMTP, SFTP."""


class Call(Effect, Generic[F]):
    pass


# A law says what a function leaves when it is called again, or in another
# order. No test proves a law: it is the word of the author. It goes on the
# statement that registers the function.
class Idempotent(Effect):
    """Two calls with one payload leave what one call leaves."""


class Commutative(Effect):
    """Two calls leave the same in any order."""


class Deterministic(Effect):
    """One payload gives one result."""


E = TypeVar("E", bound=Effect)
T = TypeVar("T")


def _same(value: Any) -> Any:
    return value


class fx(Generic[E]):
    """`fx[E](value)` returns the value as it is. The type E says what it does."""

    def __new__(cls, value: T) -> T:
        return value

    def __class_getitem__(cls, effect: Any) -> Any:
        return _same  # at run time: the value, with nothing added to it
