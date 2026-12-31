# iii-sdk

Python SDK for the [iii engine](https://iii.dev).

[![PyPI](https://img.shields.io/pypi/v/iii-sdk)](https://pypi.org/project/iii-sdk/)
[![Python](https://img.shields.io/pypi/pyversions/iii-sdk)](https://pypi.org/project/iii-sdk/)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](../../../LICENSE)

## Install

```bash
pip install iii-sdk
```

## Hello World

```python
from iii import register_worker

iii = register_worker("ws://localhost:49134")

def greet(data):
    return {"message": f"Hello, {data['name']}!"}

iii.register_function("hello::greet", greet)

result = iii.call({"function_id": "hello::greet", "payload": {"name": "world"}})
print(result)  # {"message": "Hello, world!"}
```

## API

| Operation                | Signature                                                                                  | Description                                              |
| ------------------------ | ------------------------------------------------------------------------------------------ | -------------------------------------------------------- |
| Initialize               | `register_worker(url, options?)`                                                           | Create an SDK instance and auto-connect                  |
| Register function        | `iii.register_function(id, handler, **options)`                                            | Register a function that can be called by name           |
| Define function          | `@fn` / `@fn(function_id=None, **options)` (`from iii import fn`)                          | Define at module level; every client registers it        |
| Call (await result)      | `iii.call({"function_id": id, "payload": data})`                                           | Call a function and wait for the result                  |
| Call (fire-and-forget)   | `iii.call({"function_id": id, ..., "action": CallAction.Void()})`                          | Fire-and-forget                                          |
| Call (enqueue)           | `iii.call({"function_id": id, ..., "action": CallAction.Enqueue(queue="name")})`           | Route the call through a named queue                     |
| Call through an observer | `iii.call({"observer": obs, "payload": data})`                                             | Run an observer's target from a deliver hook             |
| Stream                   | `InputStream.from_file(path)`, `OutputStream.to_file(path)`, `iii.pipe()`                  | Bytes in a call's payload or result (see Streams)        |
| Observe                  | `iii.observe("fn::id", target, options?)`                                                  | Run `target` when the function runs                      |
| Observer hooks           | `iii.on_observer_added`, `on_observer_removed`, `on_observation_match`, `on_observation_deliver` | Decide what observing a function this worker hosts means |
| Current invocation       | `iii.current_invocation()`                                                                 | The invocation the running handler serves                |
| Current client           | `current_client()` (`from iii import current_client`)                                      | The client of the running handler, else the only client  |
| Shutdown                 | `iii.shutdown()`                                                                           | Disconnect and stop background thread                    |

`register_worker()` creates the SDK instance and auto-connects to the engine.
`trigger` and `trigger_async` are deprecated aliases of `call` and
`call_async`.

### Registering Functions

```python
def create_order(data):
    return {"status_code": 201, "body": {"id": "123", "item": data["body"]["item"]}}

iii.register_function("orders::create", create_order)
```

The handler's return value is what the function's observers observe. Options:
`description`, `metadata`, `request_format`, `response_format` (extracted from
type hints when omitted), `args_format` (a JSON Schema or Pydantic model of
the observers' `args`), `private=True` (only this worker may call it; its own
calls pass the input and result by reference), `observable=False` (nobody may
observe it), `local_dispatch`, `trace_payloads` and `trace_error_details`.

A function whose input or output is a person's own data can keep it off its
own `execute` span. By default the SDK records every call's input and output as
events on the call's `execute` span (`III_DISABLE_TRACE_PAYLOADS=1` turns that
off for the whole process). `trace_payloads=False` turns it off for one
function, and a callable decides per call from its input, before the handler
runs:

```python
iii.register_function("notes::read", read_note, trace_payloads=False)
iii.register_function(
    "store::query", query, trace_payloads=lambda data: data.get("db") == "public"
)
```

This covers the function's own span. Observers that capture its calls and
callers that pass its result on record what they receive under their own
settings (`observable=False` refuses observers), and a failed call's error
message, which can quote the input, is still recorded.

`trace_error_details=False` keeps that error text out too. The span of a failed
call still ends with an error status and an `exception` event with the
`exception.type` (the error's code when it carries one, as an `InvocationError`
does, else its class), but without the message and the stacktrace, and what the
SDK logs of the failure names only that type. The caller gets the whole error,
and records it under its own settings, as does an observer that captures it:

```python
iii.register_function(
    "login::verify-code", verify_code, trace_payloads=False, trace_error_details=False
)
```

`@fn` defines a function at module level, before the client exists. Its id is
`<name of iii.worker.yaml>::<function name>` (`orders::create` below), each
part `[A-Za-z0-9_-]+`, or `function_id=` when given. Every client of the process registers each
definition when it is made, and a definition made later registers on each
live client. It takes the same options, and a handler whose first parameter
is a Pydantic model gets the payload as that model:

```python
from iii import fn, register_worker

@fn(description="Create an order")
async def create(p: CreateOrder) -> Order:
    return Order(id=p.id, total=p.qty * 3)

iii = register_worker()
```

Each schema comes from the options, else the handler's type hints, else the
`request` / `response` of the function's entry in `interface.json` (for
`register_function` too).

### Calling Functions

```python
result = iii.call({"function_id": "orders::create", "payload": {"body": {"item": "widget"}}})
```

`call()` blocks the calling thread; `await iii.call_async(...)` works from any
event loop. A call to a function this worker registered itself runs in-process
once the engine confirmed it (no frames on the wire unless someone observes
it): a sync handler on a thread of its own, an async one on the calling loop.
Pass `"dispatch": "remote"` to go through the engine anyway, or register the
function with `local_dispatch=False`.

### Streams

A stream is a value in a call's payload or result. An `InputStream` is read,
an `OutputStream` is written; every other field of the payload stays JSON.

```python
from iii import InputStream, OutputStream

# Send: the handler gets an InputStream
async def count(payload):
    total = 0
    async for chunk in payload["body"]:  # bytes chunks
        total += len(chunk)
    return {"bytes": total}

iii.register_function("files::count", count)
await iii.call_async({"function_id": "files::count", "payload": {"body": InputStream.from_file("big.csv")}})

# Return: an async generator (or an InputStream) in the result reaches the caller as an InputStream
async def export(payload):
    async def rows():
        for row in await load_rows(payload["report_id"]):
            yield (",".join(row) + "\n").encode()
    return {"report_id": payload["report_id"], "csv": rows()}

result = await iii.call_async({"function_id": "reports::export", "payload": {"report_id": "r-1"}})
async for line in result["csv"].lines():
    ...

# Sink: the handler writes an OutputStream; the call resolves once the bytes are in the file
async def render(payload):
    out = payload["out"]
    await out.send({"type": "progress", "pct": 50})  # a message: a file sink drops it
    await out.write(pdf_bytes)

await iii.call_async({"function_id": "reports::render", "payload": {"out": OutputStream.to_file("r.pdf")}})
```

Sources a payload may carry where a stream goes: `InputStream.from_bytes`,
`from_file` (a path or an open binary file), `from_iter` (a sync or async
iterable of `bytes`/`str`; a sync one is advanced on an SDK thread), an open
binary file, or an async generator. A sync generator or a text-mode file is
refused with a `TypeError` that says how to wrap it. Sinks:
`OutputStream.to_file(path)` and `OutputStream.to(binary_file)`. `iii.pipe()` (or
`await iii.pipe_async()`) returns a `Pipe` with `.input` and `.output` ends, for
reading a handler's output while the call runs.

`InputStream`: `async for`, `read_all()`, `text()`, `lines()`, `messages()`
(the JSON message frames), `frames()` (every frame in order), `tee()` and
`cancel()`. A stream has one reader: a second read, the same stream twice in
one payload, or passing on a stream already sent or read to the end raises
`StreamInUseError` (code `STREAM_IN_USE`). `tee()` gives two copies to read at
the same time (two tasks or threads): each holds at most 16 frames the other
copy read, and past that the faster reader waits for the slower one, so do not
read one copy to the end before starting the other.
`OutputStream`: `write(bytes | str)`, `send(json_value)`, `close()`,
`abort(reason)`, `keep_open()`, and `async with` (closes, or aborts on an
exception). A write after `close()` or `abort()`, or after the reader left,
raises `StreamClosedError` (code `STREAM_CLOSED`), and so does a read of an
`InputStream` that was cancelled. Both errors are also `RuntimeError`s.

- A stream the handler did not read is passed on as is when it calls another
  function with it: no bytes go through this worker.
- When the handler returns, an output it wrote is closed (aborted if the
  handler raised) and an input it partly read is cancelled. An output it never
  touched is closed when it returns, so a caller's sink always ends; the
  exception is an observer activation (an HTTP route target, for one) that
  returned a value other than `None`, which leaves it untouched (the HTTP
  worker then sends the returned value as a buffered response). When the
  handler raises, an output it never touched is left as it is.
  `out.keep_open()` keeps an output open after the handler returns.
- A call resolves once the sinks it carried finished, unless its result hands
  back a stream to write (its own sink, say): the caller writes that after the
  call returns, so the sinks then finish in the background. A
  `CallAction.Void()` call does not wait for its sinks either. A sink takes
  bytes only: what the handler sends with `send()` is dropped.
- An aborted stream raises `StreamAbortedError` (code `STREAM_ABORTED`) in its
  reader; a call whose sink was aborted rejects with it.
- `CallAction.Void()` carries streams; `CallAction.Enqueue(...)` rejects them
  with `STREAM_NOT_ALLOWED` before anything is sent.
- An observer of a streamed call sees each stream as a `StreamInfo`
  (`stream`, `direction`, `id`) in its `input` and `output`.

The stream methods that read or write (`read_all()`, `text()`, `cancel()`,
`write()`, `send()`, `close()`, `abort()`) are coroutines and work from any event
loop. From sync code, run them with `asyncio.run(...)`. `lines()`, `messages()`
and `frames()` return async iterators, not coroutines: consume one inside a
coroutine, and call it there too, since the call claims the stream's one reader.
`tee()` and `keep_open()` are plain methods.

```python
def count_sync(payload):
    return len(asyncio.run(payload["body"].read_all()))

result = iii.call({"function_id": "reports::export", "payload": {"report_id": "r-1"}})

async def csv_lines(csv):
    return [line async for line in csv.lines()]

lines = asyncio.run(csv_lines(result["csv"]))
```

`iii.call()` blocks its thread. From a thread whose event loop is running, it
refuses (with `RuntimeError`, before sending) a stream that runs on that loop:
`InputStream.from_iter()` of an async iterable, or `OutputStream.to()` of a
writer that is not a file object, made there. Use `await iii.call_async(...)`
in async code.

### Observing Functions

When `orders::create` runs, `alerts::big-order` runs:

```python
iii.observe("orders::create", "alerts::big-order")
```

The target is a registered function; it receives the `Observed` envelope
(`input`, `output` or `error`, `caller`, ...). The full form takes `args` (read
by the worker that hosts the function), `filters`, `on`, `capture` and
`deliver`, and a policy:

```python
def big_order(envelope):
    notify(envelope["input"], envelope["output"])

iii.register_function("alerts::big-order", big_order)

observer = iii.observe(
    {"function_id": "orders::create", "filters": {"input.body.total": {"$gte": 500}}},
    "alerts::big-order",
    {"max_in_flight": 4},
)
observer.ready()            # or: await observer.ready_async()
# later
observer.dispose()
```

### Hosting Observable Functions

The worker that hosts a function decides what observing it means with four
hooks. Each one overrides something iii does by default:

| Hook | What iii does by default |
|---|---|
| `on_observer_added(obs)` | accepts the observer: it becomes active and receives the function's calls. Raise `ObserveRejection` to reject it. |
| `on_observer_removed(obs)` | stops delivering to the observer and forgets it |
| `on_observation_match` | every observer wants every call |
| `on_observation_deliver(call, observers)` | runs the target of every matching observer whose `on` and filters match the call, and gives the caller the handler's return value |

`on_observer_added` and `on_observer_removed` can be set for one function or
for every function the worker hosts; both levels run, the worker's first when
an observer is added and last when it is removed. `on_observation_match` and
`on_observation_deliver` are set per function.

The methods work as decorators and as plain calls, on the client by function
id or on the `FunctionRef` that `register_function` returns. Set hooks by id
before registering the function so they run for every observer.

```python
from iii import Call, Observer, ObserveRejection

@iii.on_observer_added("inventory::on-row-changed")
def start(obs: Observer) -> None:
    if not db.has_table(obs.args["table"]):
        raise ObserveRejection("UNKNOWN_TABLE", "no such table")
    change_feed.retain(obs.args["table"])

@iii.on_observer_removed("inventory::on-row-changed")
def stop(obs: Observer) -> None:
    change_feed.release(obs.args["table"])

# an observer of table X gets the changes of table X
@iii.on_observation_match("inventory::on-row-changed")
def same_table(obs: Observer, call: Call) -> bool:
    return obs.args["table"] == call.input["table"]

iii.register_function(
    "inventory::on-row-changed",
    lambda change: change,  # an event source returns the event it is called with
    args_format={"type": "object", "required": ["table"],
                 "properties": {"table": {"type": "string"}}},
    private=True,
)

# a row change is a call of the function
iii.call({"function_id": "inventory::on-row-changed", "payload": {"table": "orders", "op": "insert", "row": {"id": 1}}})
```

`on_observation_match` takes a predicate `(obs, call) -> bool`, asked once per
active observer per call, or `observer=` and `call=` key functions for a
function with many observers. An observer wants a call when they share a key;
the SDK computes an observer's keys once, when it is accepted, and keeps an
index, so a call costs one lookup per key:

```python
iii.on_observation_match(
    "database::on-row-changed",
    observer=lambda obs: f"{obs.args['table']}|{obs.args['op']}",  # what this observer listens for
    call=lambda call: f"{call.input['table']}|{call.input['op']}",  # what this call is
)
```

iii's delivery applies the `on` and filters of the observers that matched.
The engine evaluates them for every call it routes: it holds the call's
input, caller and metadata, and takes its output or error from this worker's
answer. For those calls this worker runs only the match and deliver hooks,
and its answer names the observers the match hook matched. The engine never
sees the calls this worker makes to its own functions, so the SDK evaluates
`on` and filters for those, through an index of the filters' `$eq` and `$in`
conditions: with 1,000 observers that each filter on their own
`input.tenant`, a local call evaluates one filter. `obs.matches(call)`
evaluates one observer's `on` and filters in this worker.

`iii.is_observed(function_id, call)` tells a source whether a call would reach
anyone (on a function matched by keys, by looking up the call's keys), and
`iii.observers(function_id)` lists the active observers.

A function whose observers' answers matter, or whose calls each go to one
observer, delivers its calls itself. Its `on_observation_deliver` receives the
`Call` and the observers that matched it, calls through an observer, and
returns what the caller gets back. iii delivers nothing for that function:

```python
@iii.on_observation_deliver("http::on-request")
async def route(call, observers):
    obs = routes.match(call.input)
    if obs is None:
        return {"status_code": 404}
    if not obs.matches(call):
        return {"status_code": 422}
    return await iii.call_async({"observer": obs, "payload": call.input})
```

To send one observer something of its own, such as its initial state, call
through that observer once it is accepted. The call runs that observer's
target alone, with the payload as given:

```python
import asyncio

from iii import CallAction, ObserveRejection


async def send_state(obs):
    try:
        await obs.accepted_async()
    except ObserveRejection:
        return  # a rejected observer gets nothing
    await iii.call_async({
        "observer": obs,
        "payload": state_for(obs.args),
        "action": CallAction.Void(),
    })


@iii.on_observer_added("tmux::on-changed")
async def on_added(obs):
    asyncio.get_running_loop().create_task(send_state(obs))
```

Inside any handler, `iii.current_invocation()` returns the running invocation
(`function_id`, `invocation_id`, `caller`, `activation`, `observe_depth`). Sync
handlers and hooks run on a thread of their own started in a copy of the
caller's context, so the current invocation and the OpenTelemetry context
follow them.

A function that sets `args_format`, `private=True`, `observable=False`, an
`on_observation_match` hook or an `on_observation_deliver` hook needs an engine that
advertises `observe.v2`; against an older engine it stays unregistered, and the
SDK logs `UNSUPPORTED` once for it.

## Development

### Install in development mode

```bash
pip install -e .
```

### Type checking

```bash
mypy src
```

### Linting

```bash
ruff check src
```

## Resources

- [Documentation](https://iii.dev/docs)
- [iii Engine](https://github.com/iii-hq/iii)
- [Examples](https://github.com/iii-hq/iii-examples)
