# iii SDK for Kotlin

Kotlin SDK for the [iii engine](https://iii.dev), as an Android library (minSdk 26). An app connects as a worker: it registers functions others can call, calls functions, observes functions (subscribes to events), and streams bytes.

It is a Kotlin layer over the [Rust SDK](../rust/iii/README.md), bound with UniFFI ([`../rust/ffi`](../rust/ffi/README.md)), which handles the connection, reconnection and registration replay. Calls are `suspend` functions.

## Registration limits

This version keeps the app handler API small by using the Rust defaults of `private: false`, `observable: true` and `local_dispatch: true`. Keep credentials out of function inputs and results. The binding omits `args_format` and the host hooks for adding and removing observers, matching calls and delivering observations. A subscriber can still send arguments and filters. See the [registration limits](../rust/ffi/README.md#registration-limits).

[API reference](../../../docs/next/reference/sdk-kotlin.mdx)

## Install

The core is a Rust library built for each Android ABI. Build it, then publish the library to your local Maven repository:

```bash
cd sdk/packages/kotlin
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
cargo install cargo-ndk
scripts/build-android.sh          # arm64-v8a, armeabi-v7a, x86_64; needs the NDK
./gradlew :iii:publishReleasePublicationToMavenLocal
```

```kotlin
// settings.gradle.kts
dependencyResolutionManagement { repositories { mavenLocal(); google(); mavenCentral() } }
// app/build.gradle.kts
dependencies { implementation("dev.iii:iii-sdk-android:<version>") }   // the repository's release version
```

Or take the AAR from `iii/build/outputs/aar/iii-release.aar` (`./gradlew :iii:assembleRelease`) and add it with its dependencies: `net.java.dev.jna:jna:5.17.0@aar` (the Android build of JNA; the plain jar has no Android native library), `kotlinx-coroutines-core` and `kotlinx-serialization-json`. The app needs `android.permission.INTERNET`.

## Quickstart

```kotlin
import dev.iii.sdk.*          // III, the helpers, StreamRef, EmptyPayload
import dev.iii.sdk.ffi.*      // Worker, Invocation, IiiException, StreamFrame, ... (generated)
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.*   // JsonElement, buildJsonObject, put

@Serializable data class Greeting(val name: String)
@Serializable data class Reply(val message: String)

val worker = III.connect(engineUrl, name = "my-phone")   // such as ws://<engine host>:49134

worker.registerTyped<Greeting, Reply>("my-phone::greet", description = "Greets someone") { input, _ ->
    Reply("Hello, ${input.name}!")
}

val reply = worker.call<Greeting, Reply>("my-phone::greet", Greeting("iii"))
```

`III.connect` returns at once and connects in the background. Calls made before the connection is up wait for it; `waitUntilRegistered(timeoutMs)` waits explicitly.

## API

| Task | Kotlin |
| --- | --- |
| Connect | `III.connect(url, name, namespace, description, headers)` |
| Register a function | `worker.registerTyped<In, Out>(id) { input, invocation -> out }`, or `worker.register(id) { invocation -> jsonText }` |
| Call | `worker.call<In, Out>(id, input, namespace, timeout, metadata)` (`JsonElement` for any result; `EmptyPayload?` for none) |
| Fire and forget, emit an event | `worker.callVoid(id, input, namespace)` |
| Queue | `worker.enqueue(functionId, payload, queue, options)` |
| Subscribe to an event | `worker.observe(id, target, filters = ..., capture = listOf(Capture.INPUT))` |
| Stream bytes | `worker.pipe()`, `worker.reader(ref)`, `worker.writer(ref)` |
| Connection | `worker.connectionState()`, `worker.shutdown()` |

### Namespaces

A worker connected with `namespace = "phone"` registers its functions there. Calls default to that namespace except for `engine::*` and `configuration::*`, which use `default`. An explicit call namespace takes precedence.

```kotlin
val phone = III.connect(url, name = "phone-host", namespace = "phone")
phone.registerTyped<Play, EmptyPayload>("audio::play") { input, _ -> ...; EmptyPayload() }   // audio::play in namespace phone
val voices = phone.call<EmptyPayload, Voices>("router::voices", EmptyPayload(), namespace = "default")
```

### Events

An event is a call of a function; subscribing is observing it. The target is a function of yours:

```kotlin
worker.register("my-phone::on-order") { invocation -> println(invocation.payload()); "null" }
val observer = worker.observe(
    "orders::create",
    target = "my-phone::on-order",
    filters = buildJsonObject { put("input.total", buildJsonObject { put("\$gte", 100) }) },
    capture = listOf(Capture.INPUT),
    options = ObserveOptions(id = "my-phone-orders"),
)
observer.ready()
```

### Streams

A payload carries a stream as a `StreamRef`. Make a pipe, send one end, use the other:

```kotlin
@Serializable data class Play(val stream: StreamRef, val mime: String)

val pipe = worker.pipe()
coroutineScope {
    val done = async { worker.call<Play, JsonElement>("audio::play", Play(pipe.input().ref(), "audio/ogg"), namespace = "mac") }
    for (chunk in chunks) pipe.output().write(chunk)
    pipe.output().finish()
    done.await()
}
```

On the receiving side, `worker.reader(input.stream)` gives a `StreamReader`: collect `reader.frames`, or `readAll()`. A writer's `abort(reason)` makes the reader fail with `STREAM_ABORTED`.

### Errors

Every failure is an `IiiException`, a payload or result that does not encode or decode included (`IiiException.Json`). `error.code` is the wire code: `TIMEOUT`, `function_not_found`, `FORBIDDEN`, `STREAM_ABORTED`, or a handler's own. A handler throws `IiiException.Remote(code, detail, stacktrace)` to answer with a code of its own. Stream errors retain their codes. Ordinary application exceptions return `invocation_failed`.

### Calls from a handler

The typed `call` and `callVoid` helpers use `currentInvocation()` by default inside a `register` or `registerTyped` handler. This preserves the caller, the trace, and the observer depth that the engine counts to limit loops.

When using the generated `call`, `callVoid` or `enqueue` methods inside a handler, pass `CallOptions(within = invocation)` with the invocation the handler received. The generated methods cannot infer that context. For a queued call this supplies context to the enqueue request.

### Tracing

An app that traces its own work can pass the W3C `traceparent` of the current span on each call:

```kotlin
val order = worker.call<Cart, Order>("orders::create", cart, traceparent = traceparent)
```

`callVoid` takes it too. The generated `call`, `callVoid` and `enqueue` methods take `CallOptions(traceparent = ...)`. Read the value from the span of each action, so that concurrent actions stay in separate traces. An invalid value fails the call before it is sent.

Without `traceparent`, a call made within an invocation joins the invocation's trace, which `invocation.traceparent()` returns. Any other call has no parent and starts a trace of its own.

## Apps

- Android can stop background network access. Use a foreground service when the worker must stay reachable. Otherwise it reconnects and registers its functions again when the app resumes.
- Reconnecting in the same process preserves observer IDs. If the engine reports that the disconnect grace period expired, the SDK leaves observers with `maxFires` or `expiresInMs` disposed. If the engine has forgotten the disposal (after retention expires, eviction or a restart), it can accept replay as a new observer with fresh limits.
- To recreate a disposed observer or replace a suspended one after relaunch, call `observe` again with the same `ObserveOptions.id`, worker name and namespace. The default ID is a new UUID. Replacement during the grace period also requires the same non-empty auth context on RBAC ports.
- Each new observer starts with a fresh count and timer. `fires()` is the last count the engine reported and can lag behind activations. For a strict cap across launches, enforce the remaining allowance with durable accounting before processing each activation. Skip recreation if the allowance is unknown or exhausted.
- `expiresInMs` starts when the engine creates the observer, which may be much later than an offline request. For a strict deadline, persist it and check it before recreating the observer and again before processing each activation. Skip expired work.
- `unregister()` releases the ID locally without waiting for an engine acknowledgement. Worker readiness alone does not confirm that a particular function is available.
- A worker stays connected until `shutdown()`, as in the Rust SDK; releasing the object does not disconnect it.
- `observer.onStateChange { ... }` returns a subscription; the listener runs until its `unsubscribe()`.
- Handlers run on the SDK's thread: switch to `Dispatchers.Main` for UI work.
- R8: the library ships consumer rules that keep JNA and the bindings.

## Tests

```bash
scripts/build-android.sh
./gradlew :iii:testDebugUnitTest -Piii.hostLibDir=$PWD/../../../target/release                         # unit tests
III_URL=ws://127.0.0.1:49134 ./gradlew :iii:testDebugUnitTest -Piii.hostLibDir=$PWD/../../../target/release  # and the engine tests
```

The JVM tests load the core built for this machine (`iii.hostLibDir`). The generated bindings and native libraries are in `iii/generated/`, which `./gradlew clean` leaves alone.

## License

[Apache License 2.0](../../LICENSE)
