"""``@fn``: the inferred id, the definitions of the process and the order of the schemas."""

from __future__ import annotations

import functools
import json
import sys
import threading
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest
from observe_fake_engine import FakeEngine, answers, invoke, loop_barrier, settle, wait_until
from pydantic import BaseModel

import iii._fn as fn_module
import iii.invocation_context as invocation_context
from iii import InvocationError, fn
from iii._fn import find_manifest, manifest_name
from iii._interface import INTERFACE_ENV
from iii.iii import III


@pytest.fixture(autouse=True)
def no_definitions(monkeypatch: pytest.MonkeyPatch) -> None:
    """The definitions and the clients of the process are the test's own."""
    monkeypatch.setattr(fn_module, "_DEFINITIONS", [])
    monkeypatch.setattr(invocation_context, "_CLIENTS", [])
    monkeypatch.setenv(INTERFACE_ENV, "")


@pytest.fixture
def program(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Callable[..., Path]:
    """Makes the folder of the program, with an ``iii.worker.yaml`` of ``manifest`` text."""

    def make(manifest: str | None = "name: orders\n", folder: str = "orders") -> Path:
        root = tmp_path.resolve() / folder
        root.mkdir(parents=True, exist_ok=True)
        if manifest is not None:
            (root / "iii.worker.yaml").write_text(manifest)
        monkeypatch.setattr(fn_module, "_entry_folder", lambda: root)
        return root

    return make


def _registered(engine: FakeEngine, function_id: str) -> dict[str, Any]:
    return engine.wait_for(
        lambda: next((f for f in engine.frames_of("registerfunction") if f.get("id") == function_id), None),
        what=f"the registration of {function_id}",
    )


def _ids(engine: FakeEngine) -> list[str]:
    return [f["id"] for f in engine.frames_of("registerfunction")]


def _defined() -> list[str]:
    return [definition.function_id for definition in fn_module._DEFINITIONS]


# ---------------------------------------------------------------------------
# The manifest reader
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("text", "name"),
    [
        ("name: orders\n", "orders"),
        ('name: "orders"\n', "orders"),
        ("name: 'orders'\n", "orders"),
        ("name: 'it''s'\n", "it's"),
        ('name: "a\\"b"\n', 'a"b'),
        ("name: orders # the worker\n", "orders"),
        ('name: "orders" # the worker\n', "orders"),
        ("name:\torders\n", "orders"),
        ("name : orders\n", "orders"),  # as the Node, Go and Rust readers
        ("name:x\nname: orders\n", "orders"),  # `name:x` is not the key
        ("name\t:\torders\n", "orders"),
        ("name: orders\r\nlanguage: python\r\n", "orders"),
        ("# a comment\nlanguage: python\nname: orders\n", "orders"),
        ("build:\n  name: nested\nname: orders\n", "orders"),
        ("description: |\n  name: in text\nname: orders\n", "orders"),
    ],
)
def test_the_reader_takes_a_top_level_name(text: str, name: str | None) -> None:
    assert manifest_name(text) == name


@pytest.mark.parametrize(
    "text",
    [
        "",
        "language: python\n",
        "build:\n  name: nested\n",
        "  name: indented\n",
        "#name: orders\n",
        "name:\n",
        "name: ~\n",
        "name: null\n",
        "name: # only a comment\n",
        "name:\n  first: x\n",
        "name: [orders]\n",
        "name: {a: b}\n",
        "name: |\n  orders\n",
        "name: &anchor orders\n",
        "name: orders\n  continued\n",
        'name: "open\n',
        "name: 'open\n",
        "name:orders\n",
        "named: orders\n",
    ],
)
def test_the_reader_takes_no_other_form(text: str) -> None:
    assert manifest_name(text) is None


def test_the_nearest_manifest_at_or_above_the_folder(tmp_path: Path) -> None:
    root = tmp_path.resolve()
    (root / "iii.worker.yaml").write_text("name: outer\n")
    deep = root / "inner" / "src" / "app"
    deep.mkdir(parents=True)
    assert find_manifest(deep) == root / "iii.worker.yaml"
    (root / "inner" / "iii.worker.yaml").write_text("name: inner\n")
    assert find_manifest(deep) == root / "inner" / "iii.worker.yaml"
    assert find_manifest(root / "inner") == root / "inner" / "iii.worker.yaml"


def test_the_program_folder_is_the_folder_of_main_with_links_resolved(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    real = tmp_path.resolve() / "real"
    real.mkdir()
    (real / "main.py").write_text("")
    link = tmp_path / "link.py"
    link.symlink_to(real / "main.py")
    main = sys.modules["__main__"]
    monkeypatch.setattr(main, "__file__", str(link), raising=False)
    assert fn_module._entry_folder() == real
    monkeypatch.delattr(main, "__file__")
    assert fn_module._entry_folder() is None


def test_a_program_read_from_standard_input_has_no_folder(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    # `python < main.py` names its program `<stdin>`: as Node with no script, no folder.
    (tmp_path / "iii.worker.yaml").write_text("name: orders\n")
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(sys.modules["__main__"], "__file__", "<stdin>", raising=False)
    assert fn_module._entry_folder() is None


# ---------------------------------------------------------------------------
# The id
# ---------------------------------------------------------------------------


def test_the_inferred_id_is_the_worker_name_and_the_handler_name(
    program: Callable[..., Path], monkeypatch: pytest.MonkeyPatch
) -> None:
    program()
    monkeypatch.setenv("III_WORKER_NAME", "orders-a")  # the key of the container: ids stay the same

    @fn
    async def create(data: Any) -> Any:
        return data

    @fn(description="Get an order")
    def get(data: Any) -> Any:
        return data

    assert _defined() == ["orders::create", "orders::get"]


def test_the_manifest_of_a_folder_above_the_program_names_the_worker(
    program: Callable[..., Path], monkeypatch: pytest.MonkeyPatch
) -> None:
    root = program('\ufeffname: "orders"\n')  # a BOM, as some editors write it
    nested = root / "src"
    nested.mkdir()
    monkeypatch.setattr(fn_module, "_entry_folder", lambda: nested)

    @fn
    def create(data: Any) -> Any:
        return data

    assert _defined() == ["orders::create"]


def test_function_id_sets_the_id(program: Callable[..., Path]) -> None:
    program()

    @fn(function_id="sales::create-order")
    def create(data: Any) -> Any:
        return data

    fn(lambda data: data, function_id="sales::echo")
    assert _defined() == ["sales::create-order", "sales::echo"]


def _needs_function_id(define: Callable[[], Any], reason: str) -> None:
    with pytest.raises(ValueError) as error:
        define()
    message = str(error.value)
    assert message.startswith("@fn needs function_id: "), message
    assert reason in message, message
    assert "Pass @fn(function_id=" in message, message
    assert _defined() == []


def test_a_lambda_needs_function_id(program: Callable[..., Path]) -> None:
    program()
    _needs_function_id(lambda: fn(lambda data: data), "the handler '<lambda>' has no name")


def test_a_callable_with_no_name_needs_function_id(program: Callable[..., Path]) -> None:
    program()

    class Handler:
        def __call__(self, data: Any) -> Any:
            return data

    _needs_function_id(lambda: fn(Handler()), "the handler a Handler has no name")


def test_no_manifest_needs_function_id(program: Callable[..., Path]) -> None:
    root = program(manifest=None)

    def create(data: Any) -> Any:
        return data

    _needs_function_id(lambda: fn(create), f"no iii.worker.yaml at or above {root}")


def test_a_program_with_no_file_needs_function_id(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(fn_module, "_entry_folder", lambda: None)

    def create(data: Any) -> Any:
        return data

    _needs_function_id(lambda: fn(create), "the program has no file")


def test_a_manifest_with_no_name_needs_function_id(program: Callable[..., Path]) -> None:
    program("language: python\n")

    def create(data: Any) -> Any:
        return data

    _needs_function_id(lambda: fn(create), "has no top-level `name`")


def test_a_worker_name_with_a_dot_needs_function_id(program: Callable[..., Path]) -> None:
    program("name: acme.orders\n")

    def create(data: Any) -> Any:
        return data

    _needs_function_id(lambda: fn(create), "the worker name 'acme.orders'")
    _needs_function_id(lambda: fn(create), "has a `.`")


@pytest.mark.parametrize("name", ["my orders", "orders:v2", "'a::b'", "pedidos-ção", "acme/orders", "'@orders'"])
def test_a_worker_name_that_is_not_an_id_part_needs_function_id(program: Callable[..., Path], name: str) -> None:
    program(f"name: {name}\n")

    def create(data: Any) -> Any:
        return data

    _needs_function_id(lambda: fn(create), "is not a part of a function id")


def test_a_handler_name_that_is_not_an_id_part_needs_function_id(program: Callable[..., Path]) -> None:
    program()

    def criar_pedido_ção(data: Any) -> Any:
        return data

    _needs_function_id(lambda: fn(criar_pedido_ção), "the handler name 'criar_pedido_ção' is not a part")
    # An explicit id is only checked to be a non-empty string.
    fn(criar_pedido_ção, function_id="pedidos::criar_pedido_ção")
    assert _defined() == ["pedidos::criar_pedido_ção"]


def test_an_inferred_id_has_letters_digits_underscores_and_dashes(program: Callable[..., Path]) -> None:
    program("name: Orders_v2-eu\n")

    def create_V2(data: Any) -> Any:
        return data

    fn(create_V2)
    assert _defined() == ["Orders_v2-eu::create_V2"]


def test_an_empty_function_id_is_refused(program: Callable[..., Path]) -> None:
    program()
    with pytest.raises(ValueError, match="function_id is empty"):
        fn(lambda data: data, function_id=" ")
    with pytest.raises(TypeError, match="function_id must be str"):
        fn(lambda data: data, function_id=1)  # type: ignore[call-overload]
    with pytest.raises(TypeError, match="@fn takes a function"):
        fn("orders::create")  # type: ignore[call-overload]


def test_an_option_that_is_not_json_fails_when_defined(program: Callable[..., Path]) -> None:
    program()
    with pytest.raises(TypeError, match="metadata|not JSON"):
        fn(lambda data: data, function_id="orders::bad", metadata={"x": object()})
    with pytest.raises(TypeError, match="args_format"):
        fn(lambda data: data, function_id="orders::bad", args_format={"x": object()})
    assert _defined() == []


# ---------------------------------------------------------------------------
# Registration
# ---------------------------------------------------------------------------


def test_a_definition_before_the_client_registers_when_the_client_is_made(
    program: Callable[..., Path], connect: Callable[..., III], engine: FakeEngine
) -> None:
    program()

    @fn(description="Create an order", metadata={"team": "sales"})
    def create(data: Any) -> Any:
        return data

    connect(engine)
    frame = _registered(engine, "orders::create")
    assert frame["description"] == "Create an order"
    assert frame["metadata"] == {"team": "sales"}


def test_a_definition_after_the_client_registers_on_every_live_client(
    program: Callable[..., Path], connect: Callable[..., III], engine_factory: Callable[..., FakeEngine]
) -> None:
    program()
    first, second, gone_engine = engine_factory(), engine_factory(), engine_factory()
    connect(first)
    connect(second)
    gone = connect(gone_engine)
    gone.shutdown()

    @fn
    def create(data: Any) -> Any:
        return data

    _registered(first, "orders::create")
    _registered(second, "orders::create")
    assert "orders::create" not in _ids(gone_engine)
    assert "orders::create" not in gone._functions


def test_each_client_registers_each_definition_once(
    program: Callable[..., Path], connect: Callable[..., III], engine: FakeEngine
) -> None:
    program()

    @fn
    def before(data: Any) -> Any:
        return data

    client = connect(engine)

    @fn
    def after(data: Any) -> Any:
        return data

    _registered(engine, "orders::after")
    assert sorted(client._functions) == ["orders::after", "orders::before"]
    assert sorted(_ids(engine)) == ["orders::after", "orders::before"]


def test_a_duplicate_definition_fails(program: Callable[..., Path]) -> None:
    program()

    @fn
    def create(data: Any) -> Any:
        return data

    with pytest.raises(ValueError, match="function id 'orders::create' already registered"):
        fn(lambda data: data, function_id="orders::create")
    assert _defined() == ["orders::create"]


def test_a_registration_call_after_a_definition_fails(
    program: Callable[..., Path], connect: Callable[..., III], engine: FakeEngine
) -> None:
    program()

    @fn
    def create(data: Any) -> Any:
        return data

    client = connect(engine)
    with pytest.raises(ValueError, match="function id 'orders::create' already registered"):
        client.register_function("orders::create", lambda data: data)


def test_a_definition_after_a_registration_call_fails_and_is_not_kept(
    program: Callable[..., Path], connect: Callable[..., III], engine_factory: Callable[..., FakeEngine]
) -> None:
    program()
    first, second = engine_factory(), engine_factory()
    clean = connect(first)
    taken = connect(second)
    taken.register_function("orders::create", lambda data: data)

    def create(data: Any) -> Any:
        return data

    with pytest.raises(ValueError, match="function id 'orders::create' already registered"):
        fn(create)
    assert _defined() == []
    # The client it registered on before the failure lets it go.
    assert "orders::create" not in clean._functions


# ---------------------------------------------------------------------------
# The schemas
# ---------------------------------------------------------------------------


class Order(BaseModel):
    id: str


class Receipt(BaseModel):
    total: int


FILE_REQUEST = {"type": "object", "title": "from the file"}
FILE_RESPONSE = {"type": "object", "title": "result from the file"}


@pytest.fixture
def interface_file(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> Callable[[list[dict[str, Any]]], None]:
    def write(entries: list[dict[str, Any]]) -> None:
        file = tmp_path / "interface.json"
        file.write_text(json.dumps({"worker": "orders", "functions": entries}))
        monkeypatch.setenv(INTERFACE_ENV, str(file))

    return write


def _entry(function_id: str, request: Any = FILE_REQUEST, response: Any = FILE_RESPONSE) -> dict[str, Any]:
    return {"id": function_id, "effects": [], "grade": "declared", "laws": [], "request": request, "response": response}


def test_the_options_win_over_the_types_and_the_file(
    program: Callable[..., Path],
    interface_file: Callable[[list[dict[str, Any]]], None],
    connect: Callable[..., III],
    engine: FakeEngine,
) -> None:
    program()
    interface_file([_entry("orders::create")])
    request = {"type": "object", "title": "from the options"}
    response = {"type": "object", "title": "result from the options"}

    @fn(request_format=request, response_format=response)
    def create(data: Order) -> Receipt:
        return Receipt(total=1)

    connect(engine)
    frame = _registered(engine, "orders::create")
    assert frame["request_format"]["title"] == "from the options"
    assert frame["response_format"]["title"] == "result from the options"


def test_the_types_win_over_the_file(
    program: Callable[..., Path],
    interface_file: Callable[[list[dict[str, Any]]], None],
    connect: Callable[..., III],
    engine: FakeEngine,
) -> None:
    program()
    interface_file([_entry("orders::create")])

    @fn
    def create(data: Order) -> Receipt:
        return Receipt(total=1)

    connect(engine)
    frame = _registered(engine, "orders::create")
    assert frame["request_format"]["title"] == "Order"
    assert frame["response_format"]["title"] == "Receipt"


def test_the_file_gives_each_schema_that_the_options_and_types_do_not(
    program: Callable[..., Path],
    interface_file: Callable[[list[dict[str, Any]]], None],
    connect: Callable[..., III],
    engine: FakeEngine,
) -> None:
    program()
    interface_file([_entry("orders::create"), _entry("orders::get")])

    @fn
    def create(data: Order):
        return data

    @fn
    def get(data):
        return data

    connect(engine)
    create_frame = _registered(engine, "orders::create")
    assert create_frame["request_format"]["title"] == "Order"
    assert create_frame["response_format"] == FILE_RESPONSE
    get_frame = _registered(engine, "orders::get")
    assert get_frame["request_format"] == FILE_REQUEST
    assert get_frame["response_format"] == FILE_RESPONSE


def test_a_null_in_the_file_gives_no_schema(
    program: Callable[..., Path],
    interface_file: Callable[[list[dict[str, Any]]], None],
    connect: Callable[..., III],
    engine: FakeEngine,
) -> None:
    program()
    interface_file([_entry("orders::get", request=None, response=None)])

    @fn
    def get(data):
        return data

    connect(engine)
    frame = _registered(engine, "orders::get")
    assert "request_format" not in frame
    assert "response_format" not in frame


# ---------------------------------------------------------------------------
# Handlers
# ---------------------------------------------------------------------------


def test_fn_returns_the_handler_as_it_is(program: Callable[..., Path]) -> None:
    program()

    def create(data: Any) -> Any:
        return {"made": data}

    assert fn(create) is create
    assert fn(function_id="orders::other")(create) is create
    assert create(1) == {"made": 1}


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_defined_handler_answers_an_invocation(
    program: Callable[..., Path], connect: Callable[..., III], engine: FakeEngine, kind: str
) -> None:
    program()
    if kind == "sync":

        @fn
        def double(data: dict[str, int]) -> dict[str, int]:
            return {"value": data["value"] * 2}

    else:

        @fn
        async def double(data: dict[str, int]) -> dict[str, int]:
            return {"value": data["value"] * 2}

    connect(engine)
    _registered(engine, "orders::double")
    engine.deliver(invoke("orders::double", {"value": 21}, "inv-1"))
    answer = wait_until(lambda: answers(engine, "inv-1"), what="the answer")[0]
    assert answer["result"] == {"value": 42}


class Count(BaseModel):
    value: int


def _answer(engine: FakeEngine, function_id: str, data: Any, invocation_id: str, **fields: Any) -> dict[str, Any]:
    engine.deliver(invoke(function_id, data, invocation_id, **fields))
    found: list[dict[str, Any]] = wait_until(lambda: answers(engine, invocation_id), what="the answer")
    return found[0]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_handler_typed_with_a_model_gets_the_payload_as_the_model(
    program: Callable[..., Path], connect: Callable[..., III], engine: FakeEngine, kind: str
) -> None:
    program()
    seen: list[Any] = []
    if kind == "sync":

        @fn
        def double(data: Count) -> Count:
            seen.append(data)
            return Count(value=data.value * 2)

    else:

        @fn
        async def double(data: Count) -> Count:
            seen.append(data)
            return Count(value=data.value * 2)

    connect(engine)
    assert _registered(engine, "orders::double")["request_format"]["title"] == "Count"
    assert _answer(engine, "orders::double", {"value": 21}, "inv-1")["result"] == {"value": 42}
    assert seen == [Count(value=21)]
    # The clients register a wrapper; `fn` gave back the handler as written.
    assert fn_module._DEFINITIONS[0].handler.__wrapped__ is double


def test_a_typed_handler_still_gets_the_metadata(
    program: Callable[..., Path], connect: Callable[..., III], engine: FakeEngine
) -> None:
    program()

    @fn
    def tagged(data: Count, metadata: Any = None) -> dict[str, Any]:
        return {"value": data.value, "metadata": metadata}

    connect(engine)
    _registered(engine, "orders::tagged")
    answer = _answer(engine, "orders::tagged", {"value": 1}, "inv-1", metadata={"tenant": "a"})
    assert answer["result"] == {"value": 1, "metadata": {"tenant": "a"}}


def test_a_payload_that_is_not_the_model_fails_the_call(
    program: Callable[..., Path], connect: Callable[..., III], engine: FakeEngine
) -> None:
    program()
    ran: list[Any] = []

    @fn
    def double(data: Count) -> Count:
        ran.append(data)
        return Count(value=data.value * 2)

    connect(engine)
    _registered(engine, "orders::double")
    answer = _answer(engine, "orders::double", {"value": "many"}, "inv-1")
    assert "result" not in answer
    assert "value" in answer["error"]["message"]
    assert ran == []  # the handler never runs with the payload


class Counter:
    def __call__(self, data: Count) -> Count:
        return Count(value=data.value * 2)


class AsyncCounter:
    async def __call__(self, data: Count) -> Count:
        return Count(value=data.value * 2)


@pytest.mark.parametrize("handler", [Counter(), AsyncCounter()], ids=["sync", "async"])
def test_a_callable_object_typed_with_a_model_gets_the_payload_as_the_model(
    connect: Callable[..., III], engine: FakeEngine, handler: Any
) -> None:
    fn(handler, function_id="orders::count")
    connect(engine)
    assert _registered(engine, "orders::count")["request_format"]["title"] == "Count"
    assert _answer(engine, "orders::count", {"value": 21}, "inv-1")["result"] == {"value": 42}


def _returns_later(data: Count) -> Later:  # noqa: F821 (`Later` is never defined)
    return Count(value=data.value * 2)


def _takes_later(data: LaterInput) -> Count:  # noqa: F821 (the test defines `LaterInput`)
    return Count(value=data.value * 2)


def test_a_return_annotation_that_does_not_resolve_keeps_the_input_model(
    connect: Callable[..., III], engine: FakeEngine
) -> None:
    fn(_returns_later, function_id="orders::later")
    connect(engine)
    frame = _registered(engine, "orders::later")
    # Each schema on its own: the request type resolves, the result type does not.
    assert frame["request_format"]["title"] == "Count"
    assert "response_format" not in frame
    assert _answer(engine, "orders::later", {"value": 21}, "inv-1")["result"] == {"value": 42}


def test_an_input_model_defined_after_the_handler_is_applied(
    monkeypatch: pytest.MonkeyPatch, connect: Callable[..., III], engine: FakeEngine
) -> None:
    fn(_takes_later, function_id="orders::later")
    monkeypatch.setattr(sys.modules[__name__], "LaterInput", Count, raising=False)
    connect(engine)
    assert _registered(engine, "orders::later")["request_format"]["title"] == "Count"
    assert _answer(engine, "orders::later", {"value": 21}, "inv-1")["result"] == {"value": 42}


def test_the_options_are_kept_as_they_were_when_defined(
    connect: Callable[..., III], engine_factory: Callable[..., FakeEngine]
) -> None:
    tags = ["a"]
    request = {"type": "object", "properties": {"id": {"type": "string"}}}
    args = {"type": "object", "properties": {"every": {"type": "string"}}}
    fn(lambda data: data, function_id="orders::kept", metadata={"tags": tags}, request_format=request, args_format=args)
    first = engine_factory()
    connect(first)
    tags.append("b")
    request["properties"]["extra"] = {"type": "integer"}
    args["properties"]["extra"] = {"type": "integer"}
    second = engine_factory()
    connect(second)
    for engine in (first, second):
        frame = _registered(engine, "orders::kept")
        assert frame["metadata"] == {"tags": ["a"]}
        assert frame["request_format"] == {"type": "object", "properties": {"id": {"type": "string"}}}
        assert frame["args_format"] == {"type": "object", "properties": {"every": {"type": "string"}}}


class UntypedInput:
    def __call__(self, data, metadata=None) -> Count:
        return Count(value=data["value"] * 2)


def test_a_callable_object_with_an_untyped_input_keeps_its_response_schema(
    connect: Callable[..., III], engine: FakeEngine
) -> None:
    fn(UntypedInput(), function_id="orders::untyped")
    connect(engine)
    frame = _registered(engine, "orders::untyped")
    assert frame["response_format"]["title"] == "Count"
    assert "request_format" not in frame
    # The payload reaches the object as it is.
    assert _answer(engine, "orders::untyped", {"value": 21}, "inv-1")["result"] == {"value": 42}


def _scaled(data: Count, metadata: Any = None, *, scale: int = 1) -> Count:
    return Count(value=data.value * scale + len(metadata or {}))


def test_a_partial_keeps_its_signature_its_metadata_and_its_hints(
    connect: Callable[..., III], engine: FakeEngine
) -> None:
    fn(functools.partial(_scaled, scale=2), function_id="orders::scaled")
    connect(engine)
    frame = _registered(engine, "orders::scaled")
    assert frame["request_format"]["title"] == "Count"
    assert frame["response_format"]["title"] == "Count"
    answer = _answer(engine, "orders::scaled", {"value": 20}, "inv-1", metadata={"tenant": "a"})
    assert answer["result"] == {"value": 41}


@contextmanager
def _loop_held(client: III) -> Iterator[None]:
    """The client's SDK loop runs nothing until the block ends."""
    gate = threading.Event()
    client._loop.call_soon_threadsafe(gate.wait)
    try:
        yield
    finally:
        gate.set()


def _about(engine: FakeEngine, function_id: str, connection: int | None = None) -> list[str]:
    return [
        f["type"]
        for f in engine.frames(connection)
        if f.get("type") in ("registerfunction", "unregisterfunction") and f.get("id") == function_id
    ]


def test_a_retry_after_a_roll_back_stays_registered(
    connect: Callable[..., III], engine_factory: Callable[..., FakeEngine]
) -> None:
    a_engine, b_engine = engine_factory(), engine_factory()
    a, b = connect(a_engine), connect(b_engine)
    taken = b.register_function("orders::create", lambda data: data)

    def create(data: Any) -> Any:
        return data

    # A sends nothing until the roll-back and the retry are both made.
    with _loop_held(a):
        with pytest.raises(ValueError, match="already registered"):
            fn(create, function_id="orders::create")
        taken.unregister()
        fn(create, function_id="orders::create")
    settle(a, a_engine)
    assert _about(a_engine, "orders::create")[-1] == "registerfunction"
    assert "orders::create" in a._functions


def test_a_withdrawal_on_a_closed_connection_does_not_remove_a_later_registration(
    connect: Callable[..., III], engine: FakeEngine
) -> None:
    client = connect(engine)
    old = client.register_function("orders::create", lambda data: data)
    _registered(engine, "orders::create")
    socket = client._ws
    with _loop_held(client):
        old.unregister()
        # The connection closes after the withdrawal was asked for, before it goes out.
        client._ws = SimpleNamespace(state=SimpleNamespace(name="CLOSED"))  # type: ignore[assignment]
        client.register_function("orders::create", lambda data: data)
    loop_barrier(client)
    client._ws = socket
    engine.drop()
    engine.wait_for(lambda: len(engine.connections) == 2 and _about(engine, "orders::create", 1), what="the replay")
    settle(client, engine)
    assert _about(engine, "orders::create", 1) == ["registerfunction"]


class AsyncScaled:
    async def __call__(self, data: Count, *, scale: int = 1) -> Count:
        return Count(value=data.value * scale)


def test_a_partial_of_an_async_callable_object_runs_as_async(connect: Callable[..., III], engine: FakeEngine) -> None:
    fn(functools.partial(AsyncScaled(), scale=2), function_id="orders::scaled")
    connect(engine)
    _registered(engine, "orders::scaled")
    assert _answer(engine, "orders::scaled", {"value": 21}, "inv-1")["result"] == {"value": 42}


def test_options_over_the_message_limit_fail_when_defined(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("iii.iii._MAX_JSON_OUTBOUND_BYTES", 1024)
    with pytest.raises(InvocationError) as error:
        fn(lambda data: data, function_id="orders::big", metadata={"text": "x" * 2048})
    assert error.value.code == "payload_too_large"
    assert _defined() == []


def test_options_without_room_for_a_publication_id_fail_when_defined(monkeypatch: pytest.MonkeyPatch) -> None:
    # An engine with fx.publication.v1 gets the registration only with the id.
    untagged = fn_module._wire_json.dumps(
        fn_module.RegisterFunctionMessage(id="orders::tagged", description="x" * 100).model_dump(
            by_alias=True, exclude_none=True,
        )
    )
    monkeypatch.setattr("iii.iii._MAX_JSON_OUTBOUND_BYTES", len(untagged.encode()) + 10)
    with pytest.raises(InvocationError) as error:
        fn(lambda data: data, function_id="orders::tagged", description="x" * 100)
    assert error.value.code == "payload_too_large"
    assert _defined() == []


class Nested:
    class Input(BaseModel):
        value: int

    def __call__(self, data: Input) -> dict[str, int]:
        return {"value": data.value * 2}


class SubNested(Nested):
    pass


@pytest.mark.parametrize("handler", [Nested(), SubNested()], ids=["class", "subclass"])
def test_a_callable_object_reads_a_model_nested_in_its_class(
    handler: Nested, connect: Callable[..., III], engine: FakeEngine
) -> None:
    fn(handler, function_id="orders::nested")
    connect(engine)
    assert _registered(engine, "orders::nested")["request_format"]["title"] == "Input"
    assert _answer(engine, "orders::nested", {"value": 21}, "inv-1")["result"] == {"value": 42}


def test_a_retry_during_the_replay_of_a_reconnect_stays_registered(
    monkeypatch: pytest.MonkeyPatch, connect: Callable[..., III], engine_factory: Callable[..., FakeEngine]
) -> None:
    a_engine, b_engine = engine_factory(), engine_factory()
    a, b = connect(a_engine), connect(b_engine)
    taken = b.register_function("orders::create", lambda data: data)

    def create(data: Any) -> Any:
        return data

    identify = a._register_worker_metadata
    made: list[bool] = []

    async def identify_then_retry(ws: Any, metadata: dict[str, Any]) -> None:
        await identify(ws, metadata)
        if not made:
            # On A's loop, after the reconnect sent its identity and before its replay:
            # a roll-back on A, then a retry.
            made.append(True)
            with pytest.raises(ValueError, match="already registered"):
                fn(create, function_id="orders::create")
            taken.unregister()
            fn(create, function_id="orders::create")

    monkeypatch.setattr(a, "_register_worker_metadata", identify_then_retry)
    a_engine.drop()
    a_engine.wait_for(
        lambda: len(a_engine.connections) == 2 and _about(a_engine, "orders::create", 1), what="the replay"
    )
    settle(a, a_engine)
    assert _about(a_engine, "orders::create", 1) == ["registerfunction"]
    assert "orders::create" in a._functions
