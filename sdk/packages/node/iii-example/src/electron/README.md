# A desktop palette with Electron and iii-sdk

The Electron main process is a Node worker. The renderer can sample the desktop palette, listen for samples and read a binary grayscale ramp. It gets five [typed methods](./preload.ts). Only main knows the function IDs, engine address and channel handles.

## Run

Use Node 24 and the repository's pnpm version. From the repository root, build the workspace SDK and install Electron only for this example. The first Electron launch downloads its runtime if absent.

```sh
pnpm --filter iii-sdk... --filter @iii-hq/iii-example install --frozen-lockfile
pnpm --filter iii-sdk... build
cd sdk/packages/node/iii-example
(cd src/electron && pnpm install --ignore-workspace --lockfile=false)
pnpm exec tsc -p src/electron
cd src/electron
```

Run the offline checks from this directory. The smoke check needs a graphical session. It uses a hidden BrowserWindow, the real preload, native theme and SDK InputStream, and an in-memory substitute for engine routing.

```sh
node --test dist/ramp.test.js
pnpm exec electron dist/smoke.js
```

For the interactive app, use a disposable local iii engine from this checkout with a worker manager on port 49134. Only one instance should register the example IDs. In this directory run

```sh
III_URL=ws://127.0.0.1:49134 pnpm exec electron .
```

- Click **Sample system background**. Both the call result and the separate observation should show black in dark mode or white in light mode. If the observer is still starting, retry once connected.
- From a second worker or the CLI, call `palette::sample` with the JSON string `"foreground"`. The observation should change to the opposite shade. The device callback runs in main even without a button click.
- Click **Read grayscale ramp**. The count should reach 65536 bytes. Cancel an in-progress read, then start another. Closing or reloading the window ends the worker.

## Adapt the boundary

[Main](./window.ts) accepts only the packaged page's top frame on this window. It denies new windows and page navigation. The sandboxed preload drops IPC event objects and returns an unsubscribe function. Keep its methods specific to the app. Validate arguments again in main and validate the returned data before crossing IPC. Keep SDK errors, trace context and metadata in main.

[The worker](./worker.ts) routes calls through the engine even though it hosts both functions. It observes only successful sample outputs and sends just a shade to the page. The SDK owns reconnect and observer replay. Observations are ephemeral and samples missed during disconnect are lost. The renderer allowlist only controls local IPC. On a shared engine use worker-manager permissions to restrict who may call and observe device functions.

[The ramp reader](./ramp.ts) admits one stream and one pending read. It copies only the current byte range and caps each reply at 16 KiB and each export at 64 KiB. The renderer never receives a channel reference.

The 30-second timer starts when main receives the `InputStream`. Cancel and window close also stop that stream. If you cancel while the call is pending, main cancels the stream as soon as the SDK returns it.

The SDK call has its own five-second timeout. After that deadline the SDK ignores a late result, so main never gets a handle to cancel. The engine cleans up any unattached channel through its stale-channel sweep or when the owning worker disconnects.
