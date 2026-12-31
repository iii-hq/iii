# iii-sdk-ffi

[UniFFI](https://mozilla.github.io/uniffi-rs/) bindings of the [Rust SDK](../iii/README.md): the core of the [Swift](../../swift/README.md) and [Kotlin](../../kotlin/README.md) SDKs.

The Rust SDK owns the connection, reconnection, registration replay, observers, streams and local dispatch. Swift and Kotlin handlers run in their own async contexts. When calling generated methods from a handler, set `CallOptions.within` to its invocation so the SDK can carry the caller, observe depth and trace. The typed `call` and `callVoid` helpers do this automatically inside the native registration helpers.

## Registration limits

This version keeps the native API focused on app handlers and subscriptions. It uses fixed registration defaults and leaves the host's observer lifecycle and per-call rules in Rust.

- `FunctionOptions` omits `private` and `observable`. Registrations use the Rust defaults of `private: false` and `observable: true`. The binding cannot restrict calls to the registering worker or turn off observation. Keep credentials out of function inputs and results.
- `local_dispatch` stays at `true`. The engine can allow calls from the same worker to run in process. The bindings have no opt-out.
- `trace_payloads` and `trace_payloads_when` have no equivalent. To turn off the recording of inputs and outputs on `execute` spans for the whole process, set `III_DISABLE_TRACE_PAYLOADS=1` in its environment before you create the worker. Callers and observers in other processes follow their own settings, and a failed call's error message is still recorded.
- A function registered here has no `args_format` for observer arguments. An observer can still pass `args` to a source that declares a schema.
- The bindings omit `on_observer_added` and `on_observer_removed`. Hosts cannot use these hooks to reject a subscription or set up and release resources for it.
- The bindings omit `on_observation_match` and `on_observation_deliver`. A subscriber can still specify filters and capture fields.
- The Rust client's per-function variants of all four hooks (names ending in `_for`) are also absent.

## What crosses the boundary

- **JSON as text.** Payloads, results, metadata, filters and schemas cross as JSON strings, so each language uses its own JSON types (`Codable` in Swift, `kotlinx.serialization` in Kotlin). The Swift and Kotlin layers add typed helpers on top.
- **Handlers are foreign async callbacks.** A Swift `async` function or a Kotlin `suspend` function implements `FunctionHandler`; the Rust SDK calls it on its connection thread and awaits it.
- **Async calls** (`call`, `callVoid`, `pipe`, stream reads and writes) are Swift `async` and Kotlin `suspend` functions, driven by Tokio.
- **Trace context is explicit.** Swift and Kotlin tasks have no Rust OpenTelemetry context. A call joins the trace of `CallOptions.traceparent`, else that of `CallOptions.within`. With neither it has no parent. An invalid `traceparent` fails the call before it is sent.
- **Lifetimes, as in the Rust SDK.** A worker stays connected until `shutdown`; releasing the object does not disconnect it (on the JVM a release happens at garbage collection, which must not change behaviour). A state listener stays until its subscription's `unsubscribe`.
- **No panics cross.** A blank namespace, and registering an id twice, which the Rust SDK refuses with a panic, are `IiiError`s here; `connect` is the one constructor that can fail.

## Exported API

| Object | What it does |
| --- | --- |
| `Worker` | `connect(url, options)`, `registerFunction`, `call`, `callVoid`, `enqueue`, `observe`, `pipe`, `streamReader`, `streamWriter`, `connectionState`, `waitUntilRegistered`, `shutdown` |
| `Invocation` | One call of a registered function: `payload`, `metadata`, `functionId`, `invocationId`, `caller`, `traceparent` |
| `Observer` | `id`, `state`, `reason`, `fires`, `ready`, `onStateChange` (returns an `ObserverSubscription`), `dispose` |
| `StreamPipe`, `StreamReader`, `StreamWriter` | A pipe from the engine and its two ends: `next`, `readAll`, `cancel`; `write`, `writeText`, `finish`, `abort`, `keepOpen`; `toJson` (the ref a payload carries) |
| `IiiError` | `Remote { code, detail }`, `Stream { code, detail }`, `NotConnected`, `RegistrationRejected`, `Json`, `Other` |

Names that differ from the Rust SDK, and why:

- `StreamReader`, `StreamWriter`, `StreamPipe` instead of `InputStream`, `OutputStream`, `Pipe`: Foundation already has those three names in Swift.
- `StreamWriter.finish()` instead of `close()`: Kotlin's `AutoCloseable.close()` frees the object itself.
- `IiiError`'s text is `detail`, not `message`: Kotlin's `Throwable.message` takes that name.
- `callVoid` for a fire-and-forget call: in the other SDKs `trigger` is the old name of `call`, which waits for the result.

## Build and generate

The Swift and Kotlin packages run these for you (`scripts/build-xcframework.sh`, `scripts/build-android.sh`). By hand:

```bash
# Keep the symbol table: the bindings are read from it.
CARGO_PROFILE_RELEASE_STRIP=debuginfo cargo build -p iii-sdk-ffi --release
cargo run -p iii-sdk-ffi --features bindgen --bin uniffi-bindgen -- \
  generate --library target/release/libiii_ffi.dylib --language swift --out-dir out/swift
```

The bindings are generated from the library's own metadata, so they always match the binary they are built with. `uniffi.toml` names the Swift module (`III`) and the Kotlin package (`dev.iii.sdk.ffi`).

For `wss://`, the WebSocket client uses native roots. On iOS and Android, `rustls-native-certs` looks for certificate files and can find none. On those targets this crate also enables the Mozilla roots from `webpki-roots`. The client still verifies the certificate chain and server name.

## Tests

```bash
cargo test -p iii-sdk-ffi --locked
```

The host test checks the production WebSocket features Cargo selects for `iii-sdk` on each iOS and Android target in the build scripts. It also checks that the macOS and Linux production builds it samples use native roots alone. The Swift and Kotlin suites exercise the generated bindings against an engine on the host.

### Secure connections in CI

The Kotlin job runs `register_over_wss` twice on the Linux host through a loopback TLS proxy to the test engine. The first run trusts the temporary CA and must register. The second uses an empty native root file and only the bundled roots. The proxy must receive an unknown CA alert and registration must fail. A timeout alone does not pass the check.

The host test binary includes the bundled roots through a development dependency. Host release builds keep native roots alone. The mobile builds and their tests get the bundled roots from the mobile dependency.

On pushes to `main`, a repository with `III_SDK_TEST_WSS_URL` set also runs a positive registration check with only the bundled roots. This variable must point to a dedicated test engine behind a publicly trusted certificate and contain no credentials. Pull requests use only the local TLS proxy.

### Run against a dedicated test engine

Use a dedicated test engine behind a TLS proxy with a publicly trusted certificate. Set `III_TEST_WSS_URL` in the test process to its `wss://` endpoint. Use a URL without credentials. The test registers a worker, waits up to 15 seconds for the engine to accept it, then disconnects.

```bash
cargo test --locked -p iii-sdk-ffi --test mobile_tls -- --ignored --exact register_over_wss
```

That command tests the host. For an iOS simulator or Android emulator, configure a Cargo runner and the target toolchain (including the Android NDK for Android). Pass `--target aarch64-apple-ios-sim` or `--target aarch64-linux-android` before the test arguments. The runner must forward `III_TEST_WSS_URL` to the test process. To exercise the bundled roots alone, set `SSL_CERT_FILE` to an empty file in the test environment and leave `SSL_CERT_DIR` unset. A successful registration then requires a server chain that the bundled roots can verify.

## License

[Apache License 2.0](../../../LICENSE)
