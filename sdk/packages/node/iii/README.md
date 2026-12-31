# iii-sdk

Node.js / TypeScript SDK for the [iii engine](https://iii.dev).

[![npm](https://img.shields.io/npm/v/iii-sdk)](https://www.npmjs.com/package/iii-sdk)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](../../../LICENSE)

## Install

```bash
pnpm add iii-sdk
# or: npm install iii-sdk
```

## Hello World

```javascript
import { registerWorker } from 'iii-sdk'

const iii = registerWorker('ws://localhost:49134')

iii.registerFunction('hello::greet', async (input) => {
  return { message: `Hello, ${input.name}!` }
})

const result = await iii.call({ function_id: 'hello::greet', payload: { name: 'world' } })
```

For an Electron app, see the [desktop palette example](../iii-example/src/electron/README.md). It keeps the SDK in main and exposes typed app methods through an isolated preload.

## API

| Operation                | Signature                                                                     | Description                                                     |
| ------------------------ | ----------------------------------------------------------------------------- | --------------------------------------------------------------- |
| Initialize               | `registerWorker(url, options?)`                                               | Create and connect to the engine. Returns an `IIIClient`        |
| Register function        | `iii.registerFunction(id, handler, options?)`                                 | Register a function that can be called by id and observed       |
| Define function          | `fn(handler, options?)`                                                       | Define a function at module level: each client registers it; the id is `<worker name>::<handler name>` or `function_id` |
| Call (await)             | `await iii.call({ function_id, payload })`                                    | Call a function and wait for the result                         |
| Call (fire-and-forget)   | `iii.call({ function_id, payload, action: CallAction.Void() })`               | Call without waiting                                            |
| Call (enqueue)           | `iii.call({ function_id, payload, action: CallAction.Enqueue({ queue }) })`   | Route the call through a named queue                            |
| Observe                  | `iii.observe('fn::id' \| { function_id, args?, filters? }, target, options?)` | Call `target` on every matching call of a function              |
| Observer hooks           | `onObserverAdded`, `onObserverRemoved`, `onObservationMatch`, `onObservationDeliver` | Change what observing a function this worker hosts means       |
| Call through an observer | `await iii.call({ observer, payload })`                                       | Run an observer's target from a deliver hook                    |
| Current invocation       | `iii.currentInvocation()`                                                     | The invocation the running handler serves (caller, activation)  |
| Current client           | `currentClient()`                                                             | The client of the running handler, else the only client of the process |

`iii.trigger`, `TriggerAction` and `TriggerRequest` are deprecated aliases of
`iii.call`, `CallAction` and `CallRequest`: the same function, object and type.

### Registering Functions

```javascript
iii.registerFunction('orders::create', async (input) => {
  return { status_code: 201, body: { id: '123', item: input.body.item } }
})
```

The handler's return value is what the function's observers observe.

A function whose input or output is a person's own data can keep it off its
own `execute` span. By default the SDK records every call's input and output as
events on the call's `execute` span (`III_DISABLE_TRACE_PAYLOADS=1` turns that
off for the whole process). `tracePayloads: false` turns it off for one
function, and a predicate as `tracePayloads` decides per call from its input,
before the handler runs:

```javascript
iii.registerFunction('notes::read', readNote, { tracePayloads: false })
iii.registerFunction('store::query', query, {
  tracePayloads: (input) => input?.db === 'public',
})
```

This covers the function's own span. Observers that capture its calls and
callers that pass its result on record what they receive under their own
settings (`observable: false` refuses observers), and a failed call's error
message, which can quote the input, is still recorded. The option stays on the
worker: it is not sent to the engine.

`traceErrorDetails: false` keeps that error text out too. The span of a failed
call still ends with an error status and an `exception` event with the
`exception.type` (the `code` of an SDK error that carries one, as an
`InvocationError` does, else the error's `name`), but without the message and the stack,
and what the SDK logs of the failure names only that type. The caller gets the
whole error, and records it under its own settings, as does an observer that
captures it:

```javascript
iii.registerFunction('login::verify-code', verifyCode, {
  tracePayloads: false,
  traceErrorDetails: false,
})
```

### Calling Functions

```javascript
import { CallAction, registerWorker } from 'iii-sdk'

const iii = registerWorker('ws://localhost:49134')

const result = await iii.call({ function_id: 'orders::create', payload: { item: 'widget' } })

iii.call({ function_id: 'analytics::track', payload: { event: 'page_view' }, action: CallAction.Void() })
```

A call to a function this worker registered itself runs in-process once the
engine confirmed it (no frames on the wire unless someone observes it). Pass
`dispatch: 'remote'` to go through the engine anyway, or register the function
with `localDispatch: false`.

### Continuing an app trace

A Node app can call `iii.call` inside an active OpenTelemetry span. A
[browser app](../iii-browser/README.md) can pass the action's W3C
`traceparent` on each call. Capture it per action before awaiting other work.

By default a Node worker starts an `execute` span under the incoming parent.
With SDK tracing disabled, the Node SDK carries a valid version `00` parent
into local handlers and includes it in outgoing calls to the engine, even
after `await`. An active span injected by the app's propagator takes
precedence. The fallback forwards only `traceparent`, without baggage.

Downstream continuity depends on the route. If `iii-worker-manager`
intercepts the call with `middleware_function_id`, the engine invokes the
middleware without the incoming parent. A trace header on the response
does not show that the target received it.

The engine can still record spans when SDK tracing is off. With
[parent-based sampling](../../../../engine/src/workers/observability/README.md#advanced-sampling),
the engine follows the forwarded sampling decision for child spans.
`max_traces_per_second` limits root sampling decisions, so it does not cap
the total number of spans recorded downstream.

Keep private data out of baggage. Set `III_DISABLE_TRACE_PAYLOADS=1` on Node
workers to omit input and output events from their handler spans.

### Observing Functions

Every function is observable. When `orders::create` runs, its observers run.
The target is a registered function; it receives the `Observed` envelope
(`input`, `output` or `error`, `caller`, ...).

```javascript
iii.registerFunction('alerts::big-order', async ({ input, output }) => notify(input, output))

// every successful call
iii.observe('orders::create', 'search::reindex-order')

// only large orders
const observer = iii.observe(
  { function_id: 'orders::create', filters: { 'input.body.total': { $gte: 500 } } },
  'alerts::big-order',
)
await observer.ready()
// later
await observer.dispose()
```

Filters are evaluated where the call is. The engine evaluates them for every
call it routes, holding the call's input, caller and metadata and the
answer's output or error. The SDK evaluates them for the calls a worker makes
to its own functions in-process, which the engine never sees, and matches
each call through an index of the filters' `$eq` and `$in` conditions: with
1,000 observers that each filter on their own `input.tenant`, a call
evaluates one filter.

### Hosting Observable Functions

The worker that hosts a function decides what observing it means with four
hooks, each overriding a default:

| Hook                                 | Default                                                                       |
| ------------------------------------ | ----------------------------------------------------------------------------- |
| `onObserverAdded(obs)`               | accept the observer                                                           |
| `onObserverRemoved(obs)`             | stop delivering to it and forget it                                           |
| `onObservationMatch(obs, call)`         | every observer wants every call                                               |
| `onObservationDeliver(call, observers)` | run every matching observer whose filters match the call; return the handler's value |

`onObserverAdded` and `onObserverRemoved` can be set for every function the
worker hosts, or for one function by id or on its `FunctionRef`.
`onObservationMatch` and `onObservationDeliver` are set per function. Each method
returns its receiver, and `null` removes a hook.

An event source returns the event it is called with. `args_format` describes
the `args` its observers pass, and `private: true` lets only this worker call
it:

```javascript
import { ObserveRejection } from 'iii-sdk'

iii
  .registerFunction('inventory::on-row-changed', (change) => change, {
    args_format: { type: 'object', required: ['table'], properties: { table: { type: 'string' } } },
    private: true,
  })
  .onObserverAdded((obs) => {
    if (!db.hasTable(obs.args.table)) throw new ObserveRejection('UNKNOWN_TABLE', 'no such table')
    changeFeed.retain(obs.args.table, (op, row) =>
      iii.call({ function_id: 'inventory::on-row-changed', payload: { table: obs.args.table, op, row } }))
  })
  .onObserverRemoved((obs) => changeFeed.release(obs.args.table))
  // each change reaches the observers of its table
  .onObservationMatch((obs, call) => obs.args.table === call.input.table)

// a consumer
iii.observe({ function_id: 'inventory::on-row-changed', args: { table: 'orders' } }, 'orders::project')
```

With many observers, match by keys instead: the SDK keeps an index, one
lookup per key whatever the number of observers.

```javascript
iii.onObservationMatch('database::on-row-changed', {
  observer: (obs) => `${obs.args.table}|${obs.args.op}`, // what this observer listens for
  call: (call) => `${call.input.table}|${call.input.op}`, // what this call is
})
```

A deliver hook delivers each call itself: it receives the call and the
observers that matched it, and what it returns is what the function's caller
gets back:

```javascript
iii.onObservationDeliver('http::on-request', async (call) => {
  const route = routes.match(call.input)
  if (!route) return { status_code: 404 }
  if (!route.obs.matches(call)) return { status_code: 422 }
  return iii.call({ observer: route.obs, payload: call.input })
})
```

To send one observer something of its own, such as its initial state, call
through that observer once `obs.accepted()` resolves. The call runs that
observer's target alone, with the payload as given:

```javascript
iii.onObserverAdded('tmux::on-changed', (obs) => {
  void obs
    .accepted()
    .then(() => iii.call({ observer: obs, payload: stateFor(obs.args), action: CallAction.Void() }))
    .catch(() => {
      // a rejected observer gets nothing
    })
})
```

A worker's own call to its private function passes the input and the result
by reference: the handler and the hooks treat both as read-only, and with
`NODE_ENV=development` the SDK freezes them, so a write throws.

A function that sets `args_format`, `private: true`, `observable: false`, an
`onObservationMatch` hook or an `onObservationDeliver` hook needs an engine that
advertises `observe.v2`; against an older engine it stays unregistered, and the
SDK logs `UNSUPPORTED` once for it.

## Resources

- [Documentation](https://iii.dev/docs)
- [iii Engine](https://github.com/iii-hq/iii)
- [Examples](https://github.com/iii-hq/iii-examples)
