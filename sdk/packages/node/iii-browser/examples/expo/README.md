# A foreground worker for Expo

This example lists the number of functions visible to the app. It registers a
callback for changes and reads a fresh snapshot on connection and whenever
the observer becomes active.
Each foreground session has its own worker and callback name, so a second
device or a slow disconnect cannot take over another session's callback.

1. In a blank TypeScript Expo app, run `pnpm add iii-browser-sdk` and
   `pnpm exec expo install expo-crypto`. To test a checkout, build
   `iii-browser-sdk` and install its packed tarball instead.
2. Copy [App.tsx](./App.tsx) and [foreground.ts](./foreground.ts) into the
   app root. Replace the placeholder URL with the app's authorized `wss://`
   worker listener. Never put a service credential into the bundle.
3. Use a test namespace where this app may call `engine::functions::list`,
   register its `mobile::refresh-*` callback, and observe
   `engine::on-functions-changed`. Run the app on iOS and Android. Check
   that updates become active, change a registration, and watch the count.
   Repeat after losing the network and after backgrounding the app.

Expo supplies the web globals used here. In bare React Native, check
`WebSocket`, `URL`, `URLSearchParams`, `TextEncoder`, `TextDecoder`,
`AbortController`, `Symbol.asyncIterator` and secure `crypto.getRandomValues`
before loading the SDK. The example fills in missing randomness with
`expo-crypto`. Use byte arrays or async iterables for binary data. Some native
Blob implementations lack `stream()`.

## Lifecycle and streams

Use the cleanup returned by `foregroundWorker` as the effect cleanup. Network
loss leaves retries and registration replay to the SDK. On background or
unmount the helper aborts the session signal and shuts down the worker.
An iOS `inactive` notification alone leaves it running. Ignore late results
after abort. Shutdown rejects pending calls locally and cannot undo remote
work. The OS may suspend the app before cleanup completes.

Streams use separate sockets. Cancel streams your session still owns, including
when an awaited pipe arrives after the session ended.

```ts
const { input, output } = await worker.pipe()
const stop = () => {
  void input.cancel()
  void output.abort('session ended')
}
if (signal.aborted) {
  stop()
  return
}
signal.addEventListener('abort', stop, { once: true })
try {
  await output.write(new Uint8Array([1, 2, 3]))
  await output.close()
  const received = await input.bytes()
  if (!signal.aborted) console.log(received.length)
} finally {
  signal.removeEventListener('abort', stop)
  stop()
}
```

[React Native 0.88.2](https://unpkg.com/react-native@0.88.2/Libraries/WebSocket/WebSocket.js)
declares `bufferedAmount` but never sets it. On React Native sockets with no
finite count, the default limits are 1 MiB or 1,024 frames per writer, whichever
comes first. Queued writes count immediately, even before the socket opens.
Even awaited sends consume this allowance. There is no drain
notification to restore it. A write that would exceed it fails with
`STREAM_CLOSED` and aborts the channel before sending that write.

To change the limits for every stream of a worker, set `nativeStreamLimits`
when you connect. This example allows up to 4 MiB or 2,048 frames per writer
and the same amount of unread data per reader.

```ts
const worker = registerWorker(url, {
  nativeStreamLimits: { bytes: 4 * 1024 * 1024, frames: 2048 },
})
```

Use positive safe integers. If you omit `bytes` or `frames`, that limit keeps
its default. Higher limits use more memory on the device.

When the SDK copies a source into a channel for a call input or handler
result, it logs a warning on local overflow. The call can finish before the
copy fails, so a successful function result alone cannot confirm delivery.

For uploads beyond these limits, use a **new stream for each bounded part**. Close that
stream and wait for the receiving function to acknowledge the complete part
before starting the next. Acknowledgement does not reset a writer's allowance.
A successful write or close alone cannot confirm delivery. The sender can
finish before learning that a slow receiver aborted. Only acknowledge a part
after consuming it to a clean end and verifying its expected length.

The same limits apply to **unread queued** frames per reader. Reading frees
space. Overflow closes the socket and raises `STREAM_ABORTED` after the
already queued frames. These limits cover channel payloads only. They cannot
bound native buffers, the worker control socket, or data the app collects
with `bytes()`. Consume large downloads incrementally with `for await`.
