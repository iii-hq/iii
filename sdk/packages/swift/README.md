# iii SDK for Swift

Swift SDK for the [iii engine](https://iii.dev), for macOS 14+ and iOS 17+. An app connects as a worker: it registers functions others can call, calls functions, observes functions (subscribes to events), and streams bytes.

It is a Swift layer over the [Rust SDK](../rust/iii/README.md), bound with UniFFI ([`../rust/ffi`](../rust/ffi/README.md)), which handles the connection, reconnection and registration replay.

## Registration limits

This version keeps the app handler API small by using the Rust defaults of `private: false`, `observable: true` and `local_dispatch: true`. Keep credentials out of function inputs and results. The binding omits `args_format` and the host hooks for adding and removing observers, matching calls and delivering observations. A subscriber can still send arguments and filters. See the [registration limits](../rust/ffi/README.md#registration-limits).

[API reference](../../../docs/next/reference/sdk-swift.mdx)

## Install

The core is a Rust static library packed as `IIIFFI.xcframework`. Build it, then depend on this folder:

```bash
sdk/packages/swift/scripts/build-xcframework.sh   # macOS (arm64, x86_64), iOS, iOS Simulator
```

```swift
// Package.swift
.package(path: "../iii/sdk/packages/swift"),
// target
.product(name: "III", package: "swift"),
```

In Xcode: File > Add Package Dependencies > Add Local, and pick `sdk/packages/swift`. The script needs Rust with the `aarch64-apple-darwin`, `x86_64-apple-darwin`, `aarch64-apple-ios`, `aarch64-apple-ios-sim` and `x86_64-apple-ios` targets (`rustup target add ...`).

## Quickstart

```swift
import III

struct Greeting: Codable { let name: String }
struct Reply: Codable { let message: String }

let worker = try Worker.connect(url: "ws://127.0.0.1:49134", name: "my-app")

try worker.register("my-app::greet", description: "Greets someone") { (input: Greeting, _) in
    Reply(message: "Hello, \(input.name)!")
}

let reply: Reply = try await worker.call("my-app::greet", Greeting(name: "iii"))
```

`Worker.connect` returns at once and connects in the background. Calls made before the connection is up wait for it; `waitUntilRegistered(timeoutMs:)` waits explicitly.

## API

| Task | Swift |
| --- | --- |
| Connect | `try Worker.connect(url:name:namespace:description:headers:)` |
| Register a function | `worker.register(id) { (input: In, invocation) in Out }`, or `{ invocation in jsonText }` |
| Call | `try await worker.call(id, input, namespace:timeout:metadata:) as Out` (`EmptyPayload` for nothing) |
| Fire and forget, emit an event | `try await worker.callVoid(id, input, namespace:)` |
| Queue | `try await worker.enqueue(functionId:payload:queue:options:)` |
| Subscribe to an event | `try worker.observe(id, filters:capture:target:)` |
| Stream bytes | `try await worker.pipe()`, `worker.reader(for:)`, `worker.writer(for:)` |
| Connection | `worker.connectionState()`, `await worker.shutdown()` |

### Namespaces

A worker connected with `namespace: "mac"` registers its functions there. Calls default to that namespace except for `engine::*` and `configuration::*`, which use `default`. An explicit call namespace takes precedence.

```swift
let mac = try Worker.connect(url: url, name: "mac-host", namespace: "mac")
try mac.register("audio::play") { (input: Play, _) in ... }        // audio::play in namespace mac
let voices: Voices = try await mac.call("router::voices", EmptyPayload(), namespace: "default")
```

### Events

An event is a call of a function; subscribing is observing it. The target is a function of yours:

```swift
try worker.register("my-app::on-order") { invocation in
    let observed = invocation.payload()   // { input, output, caller, status, ... }
    return "null"
}
let observer = try worker.observe(
    "orders::create",
    filters: #"{"input.total": {"$gte": 100}}"#,
    capture: [.input],
    target: "my-app::on-order",
    options: ObserveOptions(id: "my-app-orders")
)
try await observer.ready()
```

### Streams

A payload carries a stream as a `StreamRef`. Make a pipe, send one end, use the other:

```swift
struct Play: Codable { let stream: StreamRef; let mime: String }

let pipe = try await worker.pipe()
async let done: EmptyPayload = worker.call("audio::play", Play(stream: try pipe.input().ref(), mime: "audio/ogg"), namespace: "mac")
for chunk in chunks { try await pipe.output().write(data: chunk) }
try await pipe.output().finish()
_ = try await done
```

On the receiving side, `try worker.reader(for: input.stream)` gives a `StreamReader`: `for try await frame in reader.frames`, or `readAll()`. A writer's `abort(reason:)` makes the reader fail with `STREAM_ABORTED`.

A handler can return a stream too: make a pipe, return the reader's ref, and keep writing after the handler returns.

### Errors

Every failure is an `IiiError`, a payload or result that does not encode or decode included (`.Json`). `error.code` is the wire code: `TIMEOUT`, `function_not_found`, `FORBIDDEN`, `STREAM_ABORTED`, or a handler's own. A handler throws `IiiError.Remote(code:detail:stacktrace:)` to answer with a code of its own. Stream errors retain their codes. Ordinary application errors return `invocation_failed`.

### Calls from a handler

The typed `call` and `callVoid` helpers use `Invocation.current` by default inside a `register` handler. This preserves the caller, the trace, and the observer depth that the engine counts to limit loops.

When using the generated `call`, `callVoid` or `enqueue` methods inside a handler, pass `CallOptions(within: invocation)` with the invocation the handler received. The generated methods cannot infer that context. For a queued call this supplies context to the enqueue request.

### Tracing

An app that traces its own work can pass the W3C `traceparent` of the current span on each call:

```swift
let order: Order = try await worker.call("orders::create", cart, traceparent: traceparent)
```

`callVoid` takes it too. The generated `call`, `callVoid` and `enqueue` methods take `CallOptions(traceparent:)`. Read the value from the span of each action, so that concurrent actions stay in separate traces. An invalid value fails the call before it is sent.

Without `traceparent`, a call made within an invocation joins the invocation's trace, which `invocation.traceparent()` returns. Any other call has no parent and starts a trace of its own.

## Apps

- iOS can suspend background sockets. The worker reconnects when the app resumes and registers its functions again. Calls wait up to their timeout.
- Reconnecting in the same process preserves observer IDs. If the engine reports that the disconnect grace period expired, the SDK leaves observers with `maxFires` or `expiresInMs` disposed. If the engine has forgotten the disposal (after retention expires, eviction or a restart), it can accept replay as a new observer with fresh limits.
- To recreate a disposed observer or replace a suspended one after relaunch, call `observe` again with the same `ObserveOptions.id`, worker name and namespace. The default ID is a new UUID. Replacement during the grace period also requires the same non-empty auth context on RBAC ports.
- Each new observer starts with a fresh count and timer. `fires()` is the last count the engine reported and can lag behind activations. For a strict cap across launches, enforce the remaining allowance with durable accounting before processing each activation. Skip recreation if the allowance is unknown or exhausted.
- `expiresInMs` starts when the engine creates the observer, which may be much later than an offline request. For a strict deadline, persist it and check it before recreating the observer and again before processing each activation. Skip expired work.
- `unregister()` releases the ID locally without waiting for an engine acknowledgement. Worker readiness alone does not confirm that a particular function is available.
- A worker stays connected until `shutdown()`, as in the Rust SDK; releasing the object does not disconnect it.
- `observer.onStateChange { ... }` returns a subscription; the listener runs until its `unsubscribe()`.
- `EmptyPayload`, not `Empty`: Combine already has that name.
- Handlers run on the SDK's thread: hop to the main actor for UI work.

## Example

```bash
swift run iii-example   # III_URL defaults to ws://127.0.0.1:49134
```

[`Examples/iii-example/main.swift`](Examples/iii-example/main.swift) registers a function, observes it, calls it and streams bytes through a pipe.

## Tests

```bash
scripts/build-xcframework.sh
swift test                                  # unit tests
III_URL=ws://127.0.0.1:49134 swift test     # and the engine tests
```

## License

[Apache License 2.0](../../LICENSE)
