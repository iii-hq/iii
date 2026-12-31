# Generate worker contracts offline

Generate app source from a reviewed JSON batch in the shape returned by
`engine::functions::info` with `function_ids`. This implements the offline
projection in the [codegen design](../../tech-specs/2026-06-29-codegen/README.md)
using today's `call` and `observe` APIs. It never connects to an engine.

This first set of targets covers web, desktop and mobile app clients. Python,
Rust and Go have no emitter here. Each would need its own schema mapping
and compiler tests against the corresponding SDK.

From the repository root, try the sample worker in a dedicated output directory.

```sh
cd scripts/worker-contracts
node generate.mjs test/clips.json ./dist
node generate.mjs test/clips.json ./dist --check
```

Generation replaces four files. Check mode only reads them and exits nonzero on
missing or stale output. Keep the catalog with the worker, regenerate on contract
changes and run the check in the consuming app. Use only public schema names,
namespaces and codes. The generator omits arbitrary metadata and literal values
such as examples and defaults. Keep raw discovery data out of source control.

[The sample worker](test/worker.mjs) registers the very same request, response
and observer schemas from [one catalog](test/clips.json). It accepts an existing
Node client, the `iii-sdk` module and the parsed catalog. It returns a function
that emits a ready event. No generated transport or SDK changes are required.

## Use the output

Use `workers.ts` with `iii-sdk` or `workers.browser.ts` with `iii-browser-sdk`.
Both use type-only imports. Register a target before observing, retain the SDK
handle and dispose it when your app stops listening.

```ts
import { ClipsOnReady, ClipsOpen } from './dist/workers'

client.registerFunction('app::accept', (value: unknown) => {
  return ClipsOnReady.event(value).input.labels
})
const subscription = ClipsOnReady.observe(client, 'app::accept', { folder: 'inbox' })
await subscription.ready()
try {
  const clip = await ClipsOpen.call(client, { clip_id: 'one' })
  for await (const bytes of clip.audio) consume(bytes)
} catch (error) {
  if (ClipsOpen.failure(error) !== 'CLIP_MISSING') throw error
}
```

The native targets assume the Swift `III` and Kotlin `dev.iii.sdk` bindings
proposed in [#2821](https://github.com/iii-hq/iii/pull/2821). They are optional,
unreleased dependencies. Copy `Workers.swift` into an app target using Swift 6.2
or later. Its types opt out of default main actor isolation so the SDK can
decode results off the main actor. Add
`Workers.kt` to the Kotlin app with the serialization plugin enabled and
import `generated.*`. Use the SDK to open a returned stream reference.

```swift
let clip = try await ClipsOpen.call(worker, .init(clip_id: "one", preview: nil))
let reader = try worker.reader(for: clip.audio)
let subscription = try ClipsOnReady.observe(worker, target: "app::accept", args: .init(folder: "inbox"))
```

```kotlin
val clip = ClipsOpen.call(worker, ClipsOpenInput("one"))
val reader = worker.reader(clip.audio)
val subscription = ClipsOnReady.observe(worker, "app::accept", ClipsOnReadyArgs("inbox"))
```

For native targets, decode the payload as `ClipsOnReadyEvent`. Its `input` is the event.
The native decoders and TypeScript `ClipsOnReady.event(value)` check the delivered
function ID, namespace, success status and presence of input. An observer
registration hook can change the source. A different source fails this check
even if its payload looks identical. Keep the deployed schema aligned with the
catalog. TypeScript trusts the matched source's input shape. These checks do
not authenticate a caller or validate arbitrary direct calls to the target.

`ClipsOpen.failure(error)` returns a known code or nil/null. Rethrow unhandled
errors so cancellation and transport failures reach the caller.

## Supported contracts

- Use a batch of 1–32 functions with explicit namespace and unique names.
  Function IDs such as `clips::on-ready` become `ClipsOnReady`. Generated names
  must be distinct even across namespaces. Fields use lower camel or snake case.
- Supply `request_schema` and, for callable functions, `response_schema`. Use
  strings, booleans, numbers, integers, arrays and records with named
  properties. An object with no named properties must explicitly set
  `additionalProperties: false` to represent an empty record. The generator
  rejects free-form objects. Mark required fields with `required`. Use integers
  within the JavaScript safe range. Optional fields may also be nullable via a type array
  or a two-branch `anyOf` with null. TypeScript preserves explicit null. Native
  optionals decode both missing and null and omit nil values when encoding.
  Required nullable fields are unsupported.
- Local acyclic references under `definitions` and `$defs` work, including
  documented references wrapped in a single-member `allOf`. Other unions,
  enums, maps with schema-valued additional properties, external references
  and recursive models are outside this subset. This is a structural projection.
  Validation constraints such as lengths and ranges remain the worker's job.
- Like the CLI, recognize `x-iii-stream` or an object with `channel_id`,
  `access_key` and a constant `direction`. These map to the SDK's `InputStream` (read)
  or `OutputStream` (write) in TypeScript and `StreamRef` in the native bindings.
  Open a received reference with the SDK's reader or writer for its direction.
  To send a native stream, create a pipe and pass the end the worker needs.
  For a `read` request field, send `pipe.input().ref()` and write through
  `pipe.output()` while the call runs. Finish the writer when done.
- Private functions have no call helper. Observable sources capture successful
  input only and use `args_format` for observer arguments. Requests containing
  streams omit observation helpers because delivery redacts streams.
- The optional `x-iii-error-codes` response schema annotation is specific to this
  tool. Use distinct uppercase application codes. The generator rejects reserved
  runtime codes such as `TIMEOUT` and `STREAM_ABORTED` because the SDK can raise
  them directly. A timeout leaves the worker's outcome unknown. The helper
  classifies codes only. Calls propagate the original SDK error and the engine
  does not enforce the annotation.

## Verify

The SDK Node CI job runs the generator tests and compiles both TypeScript
consumers against the SDK source trees. Swift and Kotlin checks stay manual
while the bindings are unreleased. After installing the workspace dependencies
and building the SDK helpers, run these commands from this directory.
The Swift and Kotlin tests run real serializers against small SDK test doubles.
They check call routing, decoding, failure classification and observation
arguments without a device, native library or engine.

```sh
pnpm exec tsx --test contracts.test.mjs
bash test/compile.sh typescript
bash test/compile.sh swift
# With kotlinc and kotlin on PATH, set SERIALIZATION_PLUGIN to the serialization
# compiler plugin jar and SERIALIZATION_CP to the core and JSON JVM jars joined by ":".
bash test/compile.sh kotlin
```
