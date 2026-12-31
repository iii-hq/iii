---
title: observe v2 — functions, observers, and defaults you override
tagline: "Every function is observable and there is one delivery path: a function runs, its observers fire. The worker that hosts a function changes what that means with four hooks: onObserverAdded and onObserverRemoved, for one function or the whole worker, and onObservationMatch and onObservationDeliver, for one function."
date: 2026-10-29
tags: [engine, sdk, protocol, observe, dx]
status: draft
---

# observe v2 — functions, observers, and defaults you override

> Design. Status: **draft**. Defines how a worker hosts observable functions.
> It builds on [`2026-10-13-observe`](../2026-10-13-observe/README.md)
> (shipped in 0.25) and keeps its consumer API, filter language
> ([`filters.md`](../2026-10-13-observe/filters.md)), observer lifecycle,
> policy, loop guard and local dispatch. Where this document says nothing,
> the 0.25 design applies. Triggers are removed (§11), and `call` is how a
> function is invoked (§3.1). Implementation decisions are in
> [`decisions.md`](decisions.md).

## 1. The model

There are two things: **functions** and **observers**.

```ts
iii.observe('orders::create', 'alerts::big-order')
```

When `orders::create` runs, `alerts::big-order` runs. That is the consumer
model for every function: a plain function, a cron tick, a row change, an HTTP
request. What an observer observes is the function's return value.

The worker that hosts a function decides what observing it means with four
hooks. Each one overrides something iii does by default:

| Hook | The question it answers | What iii does by default |
|---|---|---|
| `onObserverAdded(obs)` | What do I set up for this observer? Install a database trigger, start a cron job, add an HTTP route, open a queue consumer. Throw to reject it. | accepts the observer: it becomes active and receives the function's calls |
| `onObserverRemoved(obs)` | What do I tear down? | stops delivering to the observer and forgets it |
| `onObservationMatch(obs, call)` | Does this observer want this call? A cron observer of `0 9 * * *` wants that expression's ticks. | every observer wants every call |
| `onObservationDeliver(call, observers)` | I deliver this call myself: which observers, and what does the caller get back? Route an HTTP request to one route and return its response; ack a queue message with its subscriber's result. | runs the target of every matching observer whose filters match the call, and gives the caller the handler's return value |

**Scope.** `onObserverAdded` and `onObserverRemoved` can be set for one
function and for every function the worker hosts, and both levels run: when an
observer is added, the worker's hook and then the function's; when it is
removed, the function's and then the worker's. `onObservationMatch` and
`onObservationDeliver` are set per function. A function can set both: its
`onObservationDeliver` receives the observers that matched.

```ts
// every function this worker hosts: keep the event stream open while anything is observed
iii.onObserverAdded(async () => { await events.retain() })
iii.onObserverRemoved(async () => { await events.release() })

// one function, by id
iii.onObserverAdded('database::on-row-changed', async (obs) => {
  await changeFeed.watch(obs.args.db, obs.args.table)
})

// one function, chained off its registration
iii.registerFunction('database::on-row-changed', (change: RowChange) => change, { private: true, args_format: RowChangedArgs })
  .onObserverRemoved(async (obs) => { await changeFeed.release(obs.args.db, obs.args.table) })
```

**Args and filters.** `args` belong to the worker that hosts the function.
iii validates them against the function's `args_format` and hands them to its
hooks; the worker decides what they mean (a table to capture, a cron
expression, a route, a retry policy). `filters` belong to iii. They select
calls by `input`, `output`, `error`, `caller` and `metadata`, and iii evaluates
them where that is fastest: in the engine for every call it routes, which
already holds all five, and in the worker for the calls it makes to its own
functions, which the engine never sees (§8.2).

## 2. From 0.25

| 0.25 | v2 |
|---|---|
| `registerFunction(id, handler, { observe: { delivery, args_format, onObserverAdded, onObserverRemoved, allow, legacy_trigger_type } })` | `registerFunction(id, handler, { args_format?, private?, observable? })`; hooks are methods on the client or on the returned `FunctionRef` (§4.2) |
| `delivery: 'auto' \| 'owner'` | one delivery path; a function can set `onObservationMatch` and `onObservationDeliver` |
| `args_format` with `delivery: 'owner'` | `args_format` on any function |
| `obs.emit(event)` | call the function; its `onObservationMatch` says which observers want it |
| `obs.call(payload)` | in a deliver hook, `iii.call({ observer: obs, payload })`; anywhere else, a call of the function with `metadata: { for_observer: obs.id }` (§4.7) |
| an owner-delivered function refuses calls from other workers | `private: true` (§6) |
| `observe.allow: false` | `observable: false` |
| `registerTrigger({ type, function_id, config, metadata })` | `iii.observe({ function_id, args, filters }, target, { metadata })` |
| `registerTriggerType(…)` + `TriggerHandler` | a function with `args_format` and hooks |
| `iii.trigger(request)` | `iii.call(request)`; `trigger` is an alias |
| CLI `iii trigger <fn>` | `iii call <fn>`; `iii trigger` and `iii t` are aliases |
| `Observe::owner()`, `Observe::auto()`, `ObserveHandler` (Rust) | `on_observer_added`, `on_observer_removed`, `on_observation_match`, `on_observation_deliver` methods taking closures or types that implement the hook traits (§5.2) |
| `observe({ function_id }, target)` | also `observe('fn::id', target)` |
| the engine evaluates routed calls, the host evaluates local calls and emits | the engine evaluates routed calls, among the observers the host's match hook names, or none when its deliver hook delivered the call; the host evaluates its local calls (§8.2) |
| error codes `NOT_OWNER_DELIVERED`, `FILTERS_NOT_MATCHED`, `TARGET_MISMATCH`, `INVALID_OBSERVE_DESCRIPTOR` | retired |

## 3. Consumer API

```ts
// every successful call of orders::create runs alerts::big-order
iii.observe('orders::create', 'alerts::big-order')

// full form
iii.observe(
  {
    function_id: 'database::on-row-changed',
    args: { db: 'primary', table: 'orders', ops: ['insert', 'update'] },  // for the database worker
    filters: { 'caller.parent.worker_name': { $ne: 'order-projector' } },   // for iii
    capture: ['output', 'caller'],
  },
  'orders::project',
  { max_in_flight: 1 },
)
```

- **`args`** are read by the function's worker. The function's description
  says what they mean; the database worker reads `{ db, table, ops }` to
  capture that table and to deliver only its changes.
- **`filters`** select which calls reach the target, by anything in the call.
- **`capture`** chooses which parts of the call the `Observed` payload
  carries, `input`, `output`, `error`, `caller`, and `metadata` (the observed
  call's metadata), and with them which outcomes run the target (decision
  59): `input` and `output` fire on success, `error` on error; `caller` and
  `metadata` only add to the payload, so a non-empty `capture` names at least
  one of `input`, `output`, `error` (`INVALID_ARGS`). The default is `input`,
  `output`, and `caller` (`metadata` is opt-in, decision 62): successes only. `capture: []` fires on
  success with ids, status and timing only, which are always there. A success
  never carries `error`, an error never carries `output`. A function whose
  `onObservationDeliver` calls targets itself documents what they receive
  (`http::on-request` targets receive the `HttpRequest`).
- The handle (`ready()`, `state`, `onStateChange`, `dispose()`) and the
  options (`id`, `metadata`, `max_fires`, `expires_in_ms`, `max_in_flight`)
  are the 0.25 ones.
- **`id`** is held by its handle until the handle is disposed. An `observe`
  of an id a handle of the same client holds is refused at the call with
  `OBSERVER_ID_CONFLICT` and nothing is sent (Rust returns a handle in state
  `error`). Once the handle is disposed the id is free at once: the SDK
  attributes the engine's answers by the order of the frames, so the late
  `disposed` of the earlier observer never reaches the new one (decision 56).
  An observer the engine disposes frees its id on the connection that heard
  the `disposed`. On a reattached connection the engine answers the first
  `observe` of the id `disposed` when the disposal came at most
  `observers.observer_grace_ms` before the earlier connection closed, or
  while it was away, as the replay of an observer whose `disposed` was lost
  (after a `Reattach` within the grace period, or a later one within
  `observers.disposed_retention_ms`); that answer, or an `unobserve` of the
  id, frees it. When that answer's code is `OBSERVER_DISCONNECTED` and the
  observer has neither `max_fires` nor `expires_in_ms`, the SDK keeps the
  handle and observes the id again at once (decision 63).
- **A refused `observe`** (its `observeresult` is `error`) gets no other
  answer. Its handle's `dispose()` sends nothing and resolves at once; a
  `dispose()` called before the refusal arrived resolves at once in Node,
  the browser, Python and Go, and when the refusal arrives in Rust.
  The engine stores nothing for a refused `observe` and ignores an
  `unobserve` of an id none of the connection's observers holds. The replay
  of an observer the engine holds in `error` is refused with that error, and
  the engine disposes that observer as it answers (decision 56).

### 3.1 Calling functions

`call` invokes a function and resolves to its result:

```ts
const order = await iii.call({ function_id: 'orders::create', payload: { sku: 'A1', qty: 2 } })
await iii.call({ function_id: 'audit::log', payload: entry, action: CallAction.Void() })   // fire-and-forget
await iii.call({ function_id: 'audit::log', payload: entry, metadata: { tenant: 'acme' } })
```

A call can carry **metadata** beside its payload: any JSON value. The handler
receives it as its metadata argument (Node and browser: the second argument;
Python: the `metadata` parameter; Rust: `Option<Value>`; Go:
`MetadataFromContext(ctx)`), and filters read it as `metadata.*`. `null` is
the same as no metadata: on every path, local or routed, the handler receives
none (Node and browser `undefined`, Python and Rust `None`, Go `ok == false`),
and the `invokefunction` frame leaves the field out (decision 54).

| SDK | Call | Alias |
|---|---|---|
| TypeScript, browser | `iii.call(request)`, `CallRequest`, `CallAction` | `iii.trigger`, `TriggerRequest`, `TriggerAction` |
| Rust | `iii.call(CallRequest::new(id, payload))`, `CallAction` | `iii.trigger`, `TriggerRequest`, `TriggerAction` |
| Python | `iii.call(request)`, `iii.call_async(request)` | `trigger`, `trigger_async` |
| Go | `client.Call(ctx, iii.CallRequest{…})`, `iii.CallAction` | `client.Trigger`, `iii.TriggerRequest`, `iii.TriggerAction` |
| CLI | `iii call <function_id>`, with the arguments `iii trigger` takes | `iii trigger`, `iii t` |

Each alias is the same function or type under its 0.25 name, so code written
against 0.25 keeps compiling. Examples, docs and every worker use `call`.

## 4. Provider API (TypeScript)

### 4.1 Registering

```ts
iii.registerFunction<I, O>(id: string, handler: (input: I) => O | Promise<O>, options?: RegisterFunctionOptions): FunctionRef<I, O>
```

**The handler's return value is what observers observe.** It is the `output`
in their payload and in their filters. An event source's handler returns the
event:

```ts
iii.registerFunction('cron::on-tick', (tick: CronTick) => tick, options)
```

These options describe the function to the engine:

| Option | Default | Meaning |
|---|---|---|
| `description`, `metadata` | — | as in 0.25 |
| `request_format` | — | schema of the call's input |
| `response_format` | — | schema of the handler's return value: what observers observe |
| `args_format` | none | JSON Schema for observers' `args`; the engine validates them (`INVALID_ARGS`). A function without it takes no args. |
| `private` | `false` | only this worker may call the function; others may observe it (§6) |
| `observable` | `true` | `false`: nobody may observe it (`NOT_OBSERVABLE`); for functions whose payloads carry credentials |

What the worker does when its function is observed is set with hooks (§4.2).

### 4.2 Hooks

```ts
type AddedHook   = (obs: Observer) => void | Promise<void>
type RemovedHook = (obs: Observer) => void | Promise<void>
type MatchHook<I, O> =
  | ((obs: Observer, call: Call<I, O>) => boolean)                  // a predicate
  | { observer: (obs: Observer) => Key, call: (call: Call<I, O>) => Key }   // keys, indexed (§4.5)
type Key = string | readonly string[]
type DeliverHook<I, O, R = O> =
  (call: Call<I, O>, observers: readonly Observer[]) => R | Promise<R>   // returns what the caller gets back

interface IIIClient {
  onObserverAdded(hook: AddedHook | null): IIIClient                      // every function this worker hosts
  onObserverAdded(functionId: string, hook: AddedHook | null): IIIClient  // one function
  onObserverRemoved(hook: RemovedHook | null): IIIClient
  onObserverRemoved(functionId: string, hook: RemovedHook | null): IIIClient
  onObservationMatch<I, O>(functionId: string, hook: MatchHook<I, O> | null): IIIClient
  onObservationDeliver<I, O, R>(functionId: string, hook: DeliverHook<I, O, R> | null): IIIClient

  observers(functionId: string): readonly Observer[]
  isObserved(functionId: string, call?: Partial<Call>): boolean
  registerFunction(…): FunctionRef
  // call (§3.1), observe, … 
}

// the same methods with the function id filled in
interface FunctionRef<I = unknown, O = unknown> {
  readonly id: string
  onObserverAdded(hook: AddedHook | null): FunctionRef<I, O>
  onObserverRemoved(hook: RemovedHook | null): FunctionRef<I, O>
  onObservationMatch(hook: MatchHook<I, O> | null): FunctionRef<I, O>
  onObservationDeliver<R = O>(hook: DeliverHook<I, O, R> | null): FunctionRef<I, O>
  observers(): readonly Observer[]
  isObserved(call?: Partial<Call<I>>): boolean
  unregister(): void
}
```

These three do the same thing:

```ts
iii.registerFunction('cron::on-tick', (tick: CronTick) => tick, opts).onObserverAdded(start)

const onTick = iii.registerFunction('cron::on-tick', (tick: CronTick) => tick, opts)
onTick.onObserverAdded(start)

iii.onObserverAdded('cron::on-tick', start)
```

- **By id.** The id form needs no `FunctionRef`, so hooks can be grouped apart
  from the registrations or set before the function is registered. Hooks are
  stored by function id and stay in place across `unregister()` and a later
  registration of the same id. Once the worker's connection is registered, the
  SDK logs a warning for each hook id the worker has not registered, which
  catches a mistyped id.
- **Chaining.** Each method returns its receiver. `null` removes the hook.
- **Order.** When an observer is added, the worker's `onObserverAdded` runs,
  then the function's. When it is removed, the function's `onObserverRemoved`
  runs, then the worker's.

### 4.3 Observer lifecycle in the worker

- **Accepted.** An observer is accepted when every `onObserverAdded` that
  applies to it has resolved. The SDK then acks it, and it becomes active.
- **Rejected.** If an `onObserverAdded` throws, the observer is rejected with
  the thrown `ObserveRejection` (`code`, `message`), or `OBSERVE_REJECTED` for
  any other error. The `onObserverRemoved` of each level whose `onObserverAdded`
  already resolved runs, so a worker hook that retained a resource releases it.
- **Removed.** `onObserverRemoved` runs exactly once for every accepted
  observer: on `unobserve`, on disposal, when its observing worker
  disconnects, and on late rejection with `obs.reject()`, which runs it at
  once, connected or not. It never runs for an observer that was not
  accepted. An error it throws is logged; the observer is removed either way.
- **Away and back.** When an observer's observing worker disconnects, the
  observer is `suspended` for `observers.observer_grace_ms` and the host lets
  it go (`onObserverRemoved` runs). If the worker reattaches in that time, the
  host gets the observer again once its target is registered, in the order
  the observers were created, and its `onObserverAdded` runs before it is
  active again. This lets that hook deliver initial state immediately. An
  observer the new connection's session may not hold (its RBAC, or the
  observer registration hook, decision 47) is disposed `FORBIDDEN`, and the
  host hears nothing more of it.
- **Back on a new connection.** A restarted worker connects with no reattach
  token and observes under the ids it used before. An `observe` that names a
  suspended observer's id, from a connection under the same worker name in
  the same namespace, replaces that observer: the engine disposes it (the
  host already let it go, and hears nothing more about it), and the host gets
  the new observer like any other, so its `onObserverAdded` runs. A queue
  consumer keyed by observer id keeps its backlog this way. The replacement
  happens when the new observer is created: an `observe` the engine refuses
  leaves the suspended observer holding its id. From any other worker, the
  id stays taken (`OBSERVER_ID_CONFLICT`) until the grace period ends
  (decision 51). The worker name has to stay the same across restarts
  (`III_WORKER_NAME`, which a supervisor sets, or the SDK's worker name
  option). Under an SDK's default name (`hostname:pid`, or a random one in
  the browser), a restarted worker is another worker, and its `observe` of
  the id fails with `OBSERVER_ID_CONFLICT` until the grace period ends.
  A worker name is whatever a connection declares, so on an RBAC port the
  two connections must also be the same principal: their auth function
  gave both the same `context`, and one that is not empty. A session with
  no context names no one and replaces nothing. A connection on a port
  without `rbac` and an RBAC session never replace each other's observers.
- **One at a time.** For each function, the SDK runs observer hooks one at a
  time, in the order the engine announced the observers. Hooks of different
  functions run concurrently.
- **Timeout.** A hook that runs past 30 s fails the observer with
  `OWNER_TIMEOUT`, as in 0.25. The engine counts the 30 s from when the host
  moved on to the observer: its announcement, or the host's answer (or
  timeout) for the observer announced before it.

**When hooks take effect.** The SDK acks no observer of a function before the
call that registered it has returned. So a hook set by id before
`registerFunction` runs for every observer. In Node and the browser a hook
chained on `registerFunction`, or set later in the same synchronous block, does
too, since inbound messages run on the event loop. In Python, Rust and Go set
hooks by id before registering (§5.2–§5.4).

A hook set once a function already has active observers is **caught up**: the
SDK runs it for each of them at once, a throw late-rejects that observer, and
the SDK logs one warning naming the function and the number of observers that
were active without it.

### 4.4 Calls and delivery

```ts
interface Call<I = unknown, O = unknown> {
  function_id: string
  invocation_id: string
  status: 'success' | 'error'
  input: I
  output?: O                                  // the handler's return value: what observers observe
  error?: { code: string; message: string; stacktrace?: string }   // what the handler threw
  caller?: Caller
  metadata?: Record<string, unknown>
}
```

Every call of a function, local or routed, runs in the worker that hosts it,
in three steps, with iii's part of the third in the engine for a routed call:

1. **The handler runs.** Its return value is what observers observe.
2. **Observers are matched.** By default every observer of the function wants
   every call. `onObservationMatch` narrows that (§4.5).
3. **The call is delivered.** By default iii delivers it (below).
   `onObservationDeliver` takes delivery over (§4.6).

iii's delivery:

1. selects, among the matching observers, those whose `capture` fires on
   `call.status` and whose filters match the call. The engine does it for a
   routed call, with the input it forwarded and the result the worker
   answers; the worker does it for a call it makes to its own function
   (§8.2). Both evaluate the filters of a small set of observers and find
   a larger set's observers through an index of the filters' equality
   conditions once it narrows them, so a call costs at most about a scan
   plus one lookup per indexed path, and about one lookup however many
   observers filter on their own value of one path (decision 55);
2. the engine runs each target with the `Observed` payload its `capture`
   names, its policy, metadata sidecar and loop guard;
3. gives the caller the handler's return value, or rethrows its error.

It does not wait for targets. A call with no observers costs one atomic load.
The caller and the observers see the same value.

### 4.5 Matching observers

`onObservationMatch` answers one question: does this observer want this call? A
worker sets it when its args say which calls an observer wants. iii does
everything else as usual: the observer's capture, filters and policy still
apply.

As a predicate:

```ts
// an observer of expression X gets the ticks of expression X
iii.onObservationMatch('cron::on-tick', (obs, call) => obs.args.expression === call.input.expression)
```

As keys, when a function has many observers. An observer wants a call when
they share a key, and iii looks the call's keys up in an index of the observers:

```ts
// an observer of orders/insert gets inserts into orders
iii.onObservationMatch('database::on-row-changed', {
  observer: (obs) => `${obs.args.table}|${obs.args.op}`,     // what this observer listens for
  call: (call) => `${call.input.table}|${call.input.op}`,     // what this call is
})
```

- Each key function returns a string or an array of strings.
- The SDK computes an observer's keys once, when it is accepted, and files the
  observer under each; it unfiles it when it is removed.
- A call matches the observers filed under any of its keys, each once.
- Keys express wildcards by listing them. The database files an observer of
  every table under `"primary|*|insert"`, and a change matches
  `"primary|orders|insert"`, `"primary|orders|*"`, `"primary|*|insert"` and
  `"primary|*|*"`: four lookups, whatever the number of observers.

**A call for one observer.** A host sends one observer something of its own
(its current state, an event it missed) as a call of the function whose
metadata names that observer: `{ for_observer: <observer id> }` (§4.7). The
match hook gives such a call to that observer alone. A predicate compares the
two ids; key functions also file each observer under `"for_observer:<id>"` and
give such a call that one key:

```ts
iii.onObservationMatch('tmux::on-changed', {
  observer: (obs) => [obs.args.session, `for_observer:${obs.id}`],
  call: (call) => call.metadata?.for_observer ? `for_observer:${call.metadata.for_observer}` : call.input.session,
})
```

iii gives `for_observer` no meaning of its own: a function without a match
hook gives such a call to every observer. A target whose observer captures
`metadata` (opt-in, decision 62) receives `for_observer` like any other metadata, so
it can tell a call meant for it alone from an ordinary one (decision 59).

**`isObserved(call?)`** answers whether a call would reach anyone, so a source
can skip building an event nobody wants. Without a call it is true when the
function has any active observer: one atomic load. With a call, on a function
matched by keys, it is true when an observer is filed under one of the call's
keys: one hash lookup per key. On any other function the call is ignored.

### 4.6 Delivering yourself

`onObservationDeliver` is for a function whose observers' answers matter, or
whose calls each go to one observer. The hook receives the call and the
observers that matched it (a snapshot taken when the call started), delivers
the call itself, and returns what the caller gets back. iii delivers nothing
for that function.

A worker chooses observers in the match hook when an observer's args and the
call settle it: a cron expression, a table, a subscriber id. It chooses them in
the deliver hook when choosing compares observers with each other or produces
part of the payload. An HTTP request goes to the most specific of the route
patterns that fit its path, and that route's path parameters go into the
request its target receives, so `http::on-request` sets no match hook and its
deliver hook receives every active observer.

```ts
// http::on-request: each request goes to one route; its target's result is the response
iii.onObservationDeliver('http::on-request', async (call) => {
  const route = routes.match(call.input)
  if (!route) return { status_code: 404 }
  if (!route.obs.matches(call)) return { status_code: 422 }
  return iii.call({ observer: route.obs, payload: route.request })
})
```

The HTTP server gets the route's response, while observers of
`http::on-request` observe the request.

**Calling through an observer.** A call that names an observer runs that
observer's target:

```ts
iii.call({ observer: obs, payload })                                   // resolves to the target's result
iii.call({ observer: obs, payload, action: CallAction.Void() })        // fire-and-forget
```

- Only the worker that hosts the observer's function may call through it
  (`NOT_FUNCTION_OWNER`).
- The engine routes the call to the observer's stored target and applies its
  policy (`max_fires`, expiry, `max_in_flight`), metadata sidecar and loop
  guard, as for iii's delivery.
- The call runs as an activation of the observer: its target runs under the
  observing worker's session, and the payload goes as given less a top-level
  `_caller_worker_id` (decision 49). The host is the call's `caller`. The
  hook applies the observer's filters with `obs.matches(call)`, as above.
- It is the observing worker's call: a private target takes it only when
  the observing worker hosts the target (decision 57).
- It takes no metadata: its target's metadata argument is the observer's
  registration metadata (`options.metadata` of `observe`), as for iii's
  delivery. Every SDK refuses a call through an observer that names metadata
  before sending anything, with its usual error for a bad request and the
  message "a call through an observer takes no metadata; its target receives
  the observer's metadata". `null` is no metadata, so it is accepted
  (decision 53). Anything the target needs from the call goes in the payload.
- A call through an observer belongs in a deliver hook, whose function
  documents what its targets receive. To send one observer something outside
  delivery (its initial state, an event it missed), a host calls its own
  function for that observer (§4.7), and iii delivers that call like every
  other.

### 4.7 `Observer`

```ts
interface Observer {
  readonly id: string
  readonly function_id: string
  readonly args: Record<string, unknown>      // validated against args_format
  readonly filters: Filter                    // normalized
  readonly target: string                     // function id
  readonly capture: Capture[]
  readonly worker?: { worker_id: string; worker_name?: string; namespace: string } // who observes (decision 64)
  readonly agent?: { id?: string }            // the agent behind it, as the observing worker declares it
  matches(call: Partial<Call>): boolean       // capture and filters
  accepted(): Promise<void>                   // resolves once the SDK has acked the observer
  reject(code: string, message: string): void // late rejection
}

class ObserveRejection extends Error {        // thrown by onObserverAdded to reject with a code
  constructor(readonly code: string, message: string)
}
```

`accepted()` lets a provider send an observer its initial state: a call made
after it resolves reaches an active observer, since the engine handles a
connection's frames in order. The provider calls its own function with
`metadata: { for_observer: obs.id }`, and its match hook gives that call to
that observer alone (§4.5), so the target receives its initial state in the
shape it receives every call of the function, with the observer's
`capture`, filters and policy:

```ts
iii.onObserverAdded('tmux::on-changed', (obs) => {
  obs.accepted()
    .then(() => iii.call({ function_id: 'tmux::on-changed', payload: stateFor(obs.args), metadata: { for_observer: obs.id }, action: CallAction.Void() }))
    .catch(() => {})   // a rejected observer gets nothing
})
iii.onObservationMatch('tmux::on-changed', (obs, call) =>
  call.metadata?.for_observer ? call.metadata.for_observer === obs.id : obs.args.session === call.input.session)
```

The observer becomes active once its `onObserverAdded` hooks return, so the
hook starts the call without waiting for it. `accepted()` rejects with an
`ObserveRejection` when the observer is rejected first (a key function that
throws, `obs.reject`, the function released), and the host sends nothing. An
event an observer missed goes the same way.

Under RBAC middleware, a host's call of a function it does not host
privately goes through the middleware (§6, decision 46), which receives the
call's metadata as its own, and the call reaches the function with
`for_observer` only when the middleware forwards that metadata. A function
whose host sends calls for one observer is private, or its middleware
forwards the call's metadata.

An observer is a record of what was asked for. The worker sees the fields
above; the observer's metadata and its policy stay with the engine.
`worker.worker_id` is stamped by the engine; `worker.worker_name` and `agent`
are declared by the observing worker, and prove nothing on their own
(decision 64).

## 5. Every SDK

### 5.1 TypeScript (node, browser)

As in §4. Hooks may be sync or async. The browser SDK names its client
interface `ISdk`.

### 5.2 Rust

The same methods as TypeScript, on the client and on `FunctionRef`. Rust has
no overloading, so the client's per-function form takes a `_for` suffix:

| TypeScript | Rust |
|---|---|
| `iii.onObserverAdded(hook)` | `iii.on_observer_added(hook)` |
| `iii.onObserverAdded(id, hook)` | `iii.on_observer_added_for(id, hook)` |
| `iii.onObserverRemoved(hook)` | `iii.on_observer_removed(hook)` |
| `iii.onObserverRemoved(id, hook)` | `iii.on_observer_removed_for(id, hook)` |
| `iii.onObservationMatch(id, hook)` | `iii.on_observation_match_for(id, hook)` |
| `iii.onObservationDeliver(id, hook)` | `iii.on_observation_deliver_for(id, hook)` |
| `iii.onObserverAdded(null)`, `iii.onObserverAdded(id, null)` | `iii.clear_observer_added()`, `iii.clear_observer_added_for(id)` |
| `iii.onObserverRemoved(null)`, `iii.onObserverRemoved(id, null)` | `iii.clear_observer_removed()`, `iii.clear_observer_removed_for(id)` |
| `iii.onObservationMatch(id, null)`, `iii.onObservationDeliver(id, null)` | `iii.clear_observation_match_for(id)`, `iii.clear_observation_deliver_for(id)` |
| `iii.observers(id)` | `iii.observers(id)` |
| `iii.isObserved(id)`, `iii.isObserved(id, call)` | `iii.is_observed(id)`, `iii.is_observed_for(id, &call)` |
| `iii.observe(source, target)`, `iii.observe(source, target, options)` | `iii.observe(source, target)`, `iii.observe_with(source, target, options)` |
| `fn.onObserverAdded(hook)`, `fn.onObserverRemoved(hook)`, `fn.onObservationMatch(hook)`, `fn.onObservationDeliver(hook)` | `function.on_observer_added(hook)`, `function.on_observer_removed(hook)`, `function.on_observation_match(hook)`, `function.on_observation_deliver(hook)` |
| `fn.onObserverAdded(null)`, `fn.onObserverRemoved(null)`, `fn.onObservationMatch(null)`, `fn.onObservationDeliver(null)` | `function.clear_observer_added()`, `function.clear_observer_removed()`, `function.clear_observation_match()`, `function.clear_observation_deliver()` |
| `fn.observers()`, `fn.isObserved()`, `fn.isObserved(call)` | `function.observers()`, `function.is_observed()`, `function.is_observed_for(&call)` |

An optional argument or a `null` in TypeScript is a method of its own in Rust:
a `null` hook is a `clear_observer_*` or `clear_observation_*` method, the `options` of `observe` is
`observe_with`, and the `call` of `isObserved` is `is_observed_for`. On a hook
setter, `_for` marks the per-function form; on `is_observed_for`, it marks the
form that checks a call.

A hook is any value that implements the hook's trait. `Observer` is a cheap,
cloneable handle passed by value, so async closures implement the traits, and
a worker with shared state implements them on its own type.

```rust
#[async_trait]
pub trait AddedHook: Send + Sync + 'static {
    async fn on_added(&self, obs: Observer) -> Result<(), ObserveRejection>;
}
#[async_trait]
pub trait RemovedHook: Send + Sync + 'static {
    async fn on_removed(&self, obs: Observer);
}
#[async_trait]
pub trait DeliverHook: Send + Sync + 'static {
    async fn on_deliver(&self, call: Call, observers: Vec<Observer>) -> Result<Value, Error>;
}

// onObservationMatch: a predicate, or keys that iii indexes. Key functions borrow
// from their argument, so looking a call up allocates nothing.
impl Match {
    pub fn predicate(f: impl Fn(&Observer, &Call) -> bool + Send + Sync + 'static) -> Self;
    pub fn keys(
        observer: impl for<'a> Fn(&'a Observer) -> Keys<'a> + Send + Sync + 'static,
        call: impl for<'a> Fn(&'a Call) -> Keys<'a> + Send + Sync + 'static,
    ) -> Self;
}
// Keys<'a> converts from &str, String, Option<…> and Vec<…> of them

// one function, by id: set before registering, so it sees every observer (§4.3)
iii.on_observer_added_for("database::on-row-changed", change_feed.clone());   // ChangeFeed: AddedHook
iii.on_observer_removed_for("database::on-row-changed", change_feed.clone()); // ChangeFeed: RemovedHook
iii.on_observation_match_for("database::on-row-changed", Match::keys(observer_keys, call_keys));

iii.register_function(
    "database::on-row-changed",
    RegisterFunction::new(|change: RowChangedEvent| Ok::<_, Error>(change))
        .args_format::<RowChangedArgs>()
        .private(),
);

// every function this worker hosts, as a closure
let events = events.clone();
iii.on_observer_added(move |_obs: Observer| {
    let events = events.clone();
    async move { events.retain().await; Ok(()) }
});

// for one observer, under a match hook that honors for_observer (§4.7)
iii.call(CallRequest::new("tmux::on-changed", state).metadata(json!({ "for_observer": obs.id() }))).await?;

// through an observer, in a deliver hook (§4.6)
iii.call(CallRequest::observer(&obs, payload)).await?;
```

### 5.3 Python

```python
@iii.on_observer_added("database::on-row-changed")   # by function id, before registering
async def install(obs):
    await change_feed.watch(obs.args["db"], obs.args.get("table"))

@iii.on_observer_added("cron::on-tick")         # by function id
async def start(obs): ...

@iii.on_observer_added                          # every function this worker hosts
async def retain(obs): ...

row_changed = iii.register_function("database::on-row-changed", lambda change: change,
                                    args_format=RowChangedArgs, private=True)
row_changed.on_observation_match(observer=observer_keys, call=call_keys)      # keys
# or: row_changed.on_observation_match(lambda obs, call: obs.args["table"] == call.input["table"])

# for one observer, under a match hook that honors for_observer (§4.7)
await iii.call_async({"function_id": "tmux::on-changed", "payload": state, "metadata": {"for_observer": obs.id}})

# through an observer, in a deliver hook (§4.6)
await iii.call_async({"observer": obs, "payload": payload})
```

The methods work as decorators and as plain calls.

### 5.4 Go

Go follows the Rust table with a `For` suffix (`OnObserverAddedFor`,
`OnObservationMatchFor`, `IsObservedFor`). `Observe` takes a `Source`, so Go adds
`client.ObserveFunction(id, target, opts...)` for `observe('fn::id', target)`
(decision 23).

```go
// by function id, before registering, so it sees every observer (§4.3)
client.OnObserverAddedFor("database::on-row-changed", func(ctx context.Context, obs *iii.Observer) error {
    return changeFeed.Watch(ctx, obs.Args)
})
client.OnObserverAddedFor("cron::on-tick", start)   // by function id
client.OnObserverAdded(retain)                      // every function this worker hosts

rowChanged, err := client.RegisterFunction("database::on-row-changed", iii.Identity,   // returns the event it is called with
    iii.FunctionOptions{ArgsFormat: rowChangedArgs, Private: true})
if err != nil {
    return err
}
rowChanged.OnObservationMatch(iii.MatchKeys(observerKeys, callKeys))   // or iii.MatchFunc(func(obs *iii.Observer, call *iii.Call) bool { … })

// for one observer, under a match hook that honors for_observer (§4.7)
_, err = client.Call(ctx, iii.CallRequest{FunctionID: "tmux::on-changed", Payload: state,
    Metadata: json.RawMessage(`{"for_observer":"` + obs.ID + `"}`)})

// through an observer, in a deliver hook (§4.6)
out, err := client.Call(ctx, iii.CallRequest{Observer: obs, Payload: payload})
```

## 6. `private` functions

An event source is observed by everyone and called only by its own worker. A
call from another worker would be a forged tick, request or row change
carrying the source's identity.

`private: true` expresses that:

- The engine accepts an `InvokeFunction` of a private function only from the
  connection that hosts it. Any other connection, and the engine itself
  (hooks, middleware), gets `FORBIDDEN`. A call through an observer is the
  observing worker's call, and an activation is the engine's (decision 57).
- A private function is observable, and its observers receive every call its
  worker makes.
- A private function cannot be an observer's target (`FORBIDDEN` at `observe`).
- A call of a private function from the connection that hosts it skips RBAC
  middleware, since the middleware's forward would come from another
  connection, and `functionregistered` offers `local_dispatch` for a function
  the session hosts privately, also under middleware (decision 46).
- **A worker's call to its own private function passes the input and the
  result by reference.** Nobody else can see either value, so the SDK copies
  neither, and the handler and hooks treat both as read-only. Development
  builds of the Node SDK freeze them, so a write throws. An observer's target
  receives its own copy, serialized when the call matches.

Any function can be private; event sources are the common case.

## 7. Hosts and instances

A function id has one host per namespace: the engine rejects a second
registration of the same id with `FUNCTION_NAMESPACE_CONFLICT`. Observer hooks
therefore run once per observer, in that host, and a cron expression or a
database trigger is set up once however many instances of the worker run.

A second instance refused with `FUNCTION_NAMESPACE_CONFLICT` keeps serving
its other functions and does not register the function again (decision 21).
When the host disconnects, the function's observers go `pending`; the next
worker that registers the function (the host restarted, or another instance)
receives the current observers in `functionregistered`, runs its hooks for
each, and they become active again. An observer whose observing worker is
away is not among them; the function's host gets it when that worker
reattaches, or gets its replacement when the worker, back on a new
connection under the same worker name, observes under its id again (§4.3).
Keeping a host running (restarts, one instance at a time across a deploy) is
the platform's job.

## 8. Wire protocol

### 8.1 Feature

SDKs and the engine advertise `observe.v2`. §8 applies between two
`observe.v2` parties; §11 covers the rest.

### 8.2 Who delivers

The worker that hosts a function runs its handler and hooks for every call,
and iii's delivery evaluates the observers' capture and filters where the call
is (decision 55):

- **Local call.** The worker evaluates them, and the matches go to the
  engine in a batched `invocationsobserved` report, as in 0.25. Nothing is
  sent when nothing matches.
- **Routed call.** The engine always sends an `invocation_id` to the host, so
  every routed call has an `invocationresult`. The SDK runs the handler and
  the function's hooks. The engine evaluates the observers' capture and filters:
  it already holds the call's input, caller and metadata, and the result is
  the handler's return value, so delivery costs no extra frame (decision
  55). The answer says among which observers:

```jsonc
// no match hook, no deliver hook: every active observer of the function
{ "type": "invocationresult", "invocation_id": "c3f…", "result": { … } }
// a match hook: the observers it matched, [] when none (or no observer was active)
{ "type": "invocationresult", "invocation_id": "c3f…", "result": { … },
  "matched": ["5b0c…", "a07…"] }
// a deliver hook: it delivered the call; the engine activates nothing
{ "type": "invocationresult", "invocation_id": "c3f…", "result": { … },
  "delivered": true }
```

  With `matched`, the engine evaluates only the named observers that are
  active observers of the invoked function. The payload carries the call's
  input and, as `output`, the handler's return value. Only the function's
  host answers for its observers: an answer from another connection
  activates nothing (`REPORTER_NOT_OWNER`, decision 55). `matched` is absent
  when the function has no match hook. An answer too large to send is
  answered `payload_too_large`, with `delivered: true` when the deliver hook
  delivered the call and `matched: []` otherwise, so the error activates no
  observer.
- **Through an observer.** An `invokefunction` with `activation.observer_id`.
  The engine checks that the observer exists, that the sender hosts its
  function, and that it is active, then applies policy and routes to the
  observer's stored target. The target's `metadata` is the observer's
  registration metadata; the engine reads none from the frame, as it reads no
  namespace from it (decisions 13, 53).

**A handler that returns its input.** When the handler's return value is its
input (the same value, as for every event source), an `invocationsobserved`
item carries the value once and sets `"output_is_input": true`; the engine
fills `output` from `input`. Event sources send each event once, whatever the
observers capture. A routed call needs no flag: the engine takes `output` from
the `invocationresult` it already receives.

The engine evaluates every active observer of a call to a host without
`observe.v2` and of a call of an engine-hosted source.

### 8.3 `registerfunction`

```jsonc
{ "type": "registerfunction", "id": "database::on-row-changed",
  "request_format": { … }, "response_format": { … }, "args_format": { … },
  "private": true }
```

`private: false` and `observable: true` are the defaults and are omitted.
Hooks stay in the SDK. The 0.25 `observe` object is decoded from
any connection (decisions 1, 37).

### 8.4 Observer messages

`observeradded`, `observerremoved`, `observerack` and `functionregistered` are
the 0.25 messages; §4.3 says when the SDK sends `observerack`.

The engine answers every `observe` with exactly one `observeresult`, and
sends a connection its observe answers in the order it read that
connection's messages, so an SDK tells the observers of a reused id apart by
order: an `observeresult` answers the oldest `observe` of the id still
unanswered, and an `observerstatechanged` is about the newest observer of the
id whose `observeresult` arrived (decision 56).

### 8.5 Error codes

| Code | When |
|---|---|
| `NOT_FUNCTION_OWNER` | engine: a call through an observer from a connection that does not host the observer's function |
| `OBSERVER_ID_CONFLICT` | engine: an `observe` whose id an observer holds: the same connection's, with a different spec, or another connection's. A suspended observer's own worker, back on a new connection under the same worker name and namespace, replaces it (decision 51). SDK: an `observe` whose id a handle of the same client holds, refused before anything is sent (decision 56) |
| `OBSERVER_NOT_FOUND`, `OBSERVER_NOT_ACTIVE`, `OVERFLOW`, `LOOP_GUARD`, `TIMEOUT` | engine: activation checks and policy, as in 0.25 §3.5 |
| `FORBIDDEN` | engine: a call to a private function from another connection; a private function as a target; RBAC |
| `OBSERVE_REJECTED`, `OWNER_TIMEOUT` | an `onObserverAdded` threw a plain error, or ran past 30 s |
| `UNSUPPORTED` | SDK: a function that needs `observe.v2` on an engine without it (§11) |

All other codes are the 0.25 ones.

## 9. Engine changes

| Change | Where |
|---|---|
| Advertise `observe.v2`; record it per connection | `engine/src/engine/mod.rs` |
| For routed calls to `observe.v2` hosts, evaluate among the observers `invocationresult.matched` names, or none when it says `delivered` (decision 55); match every evaluation through `iii_filter::FilterIndex` | `engine/src/invocation/mod.rs`, `engine/src/observer/`, `crates/iii-filter` |
| `output_is_input` on `invocationsobserved` items | `engine/src/protocol.rs`, `engine/src/observer/` |
| Top-level `args_format`, `private`, `observable` on `RegisterFunction`; `args_format` on any function | `engine/src/protocol.rs`, `engine/src/observer/registry.rs` |
| `private`: accept invocations only from the host; refuse it as a target | invoke path in `engine/src/engine/mod.rs`; `observe` validation |
| Activations: check observer, host and state, then policy | `engine/src/observer/` |
| `invocationsobserved`: accept call reports only | `engine/src/observer/` |
| Remove the trigger registry, trigger messages, trigger builtins, the trigger RBAC hook, the legacy shim and owner delivery; warn once per connection and message type on a removed trigger message | `engine/src/trigger.rs`, `engine/src/protocol.rs`, `engine/src/engine/mod.rs`, `engine/src/observer/` |
| `iii call` subcommand, with `iii trigger` and `iii t` as its aliases | `engine/src/main.rs`, `engine/src/cli_call/` |

Registry, lifecycle, revisions, acks, policy, loop guard, observer builtins,
metrics and the observer RBAC hook keep their 0.25 behavior.

## 10. The workers

Checked against `iii-hq/workers` at `43f0799`. The workers are Rust; the
examples are TypeScript for brevity, and §5.2 is the Rust shape.

### 10.1 database: `database::on-row-changed`

`onObserverAdded` installs native capture, plain code calls the function, and
`onObservationMatch` gives each change to the observers of its database, table and
operation, by keys. `onObserverRemoved` releases the worker's hold on the
table; the capture triggers stay, because every process and connection that
captures the table shares them.

```ts
const rowKey = (db: string, table: string, op: string) => `${db}|${table}|${op}`

const rowChanged = iii.registerFunction('database::on-row-changed', (change: RowChange) => change, {
  request_format: RowChangeSchema, response_format: RowChangeSchema,
  args_format: RowChangedArgsSchema, private: true,
})
  .onObserverAdded(async (obs) => {
    const { db, table } = obs.args as RowChangedArgs
    if (!config.has(db)) throw new ObserveRejection('UNKNOWN_DB', `no database '${db}'`)
    if (config.native(db)) await changeFeed.watch(db, table)   // CREATE TRIGGER … pg_notify(…)
  })
  .onObserverRemoved(async (obs) => {
    await changeFeed.release(obs.args.db, obs.args.table)        // the capture triggers stay: other processes share them
  })
  .onObservationMatch({
    observer: ({ args }) => (args.ops ?? ['*']).map((op) => rowKey(args.db, args.table ?? '*', op)),
    call: ({ input }) => [input.table, '*'].flatMap((t) => [input.op, '*'].map((op) => rowKey(input.db, t, op))),
  })

// a notification from the database becomes a call
changeFeed.onChange(async (n) => {
  const change = toRowChange(n)
  if (!rowChanged.isObserved({ input: change })) return
  await iii.call({ function_id: 'database::on-row-changed', payload: change })
})
```

On a `capture: statements` database, `database::execute` calls the function
after each committed write, so `caller.parent` names the worker that wrote the
row. The args are `{ db, table?, ops? }`. In
`workers/database/src/row_changes/capture.rs`, observers live in the match
index and the handler returns the change it is called with.

### 10.2 cron: `cron::on-tick`

`onObserverAdded` starts the expression's job; `onObservationMatch` gives each
tick to that expression's observers.

```ts
iii.registerFunction('cron::on-tick', (tick: CronTick) => tick, {
  request_format: CronTickSchema, response_format: CronTickSchema,
  args_format: CronArgsSchema, private: true,
})
  .onObserverAdded((obs) => {
    const { expression } = obs.args as CronArgs
    scheduler.retain(expression, (scheduled_time) =>        // throws INVALID_CRON_EXPRESSION
      iii.call({ function_id: 'cron::on-tick',
        payload: { expression, scheduled_time, actual_time: now() } }))
  })
  .onObserverRemoved((obs) => scheduler.release(obs.args.expression))
  .onObservationMatch((obs, call) => obs.args.expression === call.input.expression)
```

`scheduler.retain` runs one job per distinct expression, as `scheduler.rs`
does, and `release` stops it with its last observer.

### 10.3 http: `http::on-request`

`onObservationDeliver` routes each request to one observer, and that target's
result is the response.

```ts
const routes = new RouteTable()

iii.registerFunction('http::on-request', (request: HttpRequest) => request, {
  request_format: HttpRequestSchema, response_format: HttpRequestSchema,
  args_format: HttpRouteArgsSchema, private: true,
})
  .onObserverAdded((obs) => routes.add(obs))                 // throws HTTP_ROUTE_CONFLICT
  .onObserverRemoved((obs) => routes.remove(obs.id))
  .onObservationDeliver<HttpResponse>(async (call) => {
    const match = routes.match(call.input.method, call.input.path)   // /users/:id → path_params
    if (!match) return { status_code: 404 }
    if (!match.obs.matches(call)) return { status_code: 422 }
    await runMiddleware(match, call.input)
    return iii.call({ observer: match.obs, payload: { ...call.input, path_params: match.params } })
  })

server.on('request', async (req, res) =>
  send(res, await iii.call({ function_id: 'http::on-request', payload: toHttpRequest(req) })))
```

The request and the response pass by reference between the server and the
hook (§6). Every request is a call of `http::on-request` in traces.

### 10.4 queue: `queue::on-message`

Each observer is a subscriber with its own consumer, retries and group. A
message is a call of the function with the subscriber's observer id in its
metadata, and the target's result acks it.

```ts
iii.registerFunction('queue::on-message', (message: QueueMessage) => message, {
  request_format: QueueMessageSchema, response_format: QueueMessageSchema,
  args_format: SubscriberSpecSchema, private: true,
})
  .onObserverAdded((obs) => consumers.start(obs.id, obs.args))     // INVALID_ARGS, OBSERVER_ID_CONFLICT
  .onObserverRemoved((obs) => consumers.stop(obs.id))
  .onObservationMatch({ observer: (obs) => obs.id, call: (call) => call.metadata?.subscriber ?? '' })
  .onObservationDeliver<unknown>(async (call, [obs]) => {
    if (!obs) throw new ObserveRejection('OBSERVER_NOT_ACTIVE', 'subscriber removed')   // retried, then dead-lettered
    if (!obs.matches(call)) return null                      // a filter miss acks
    return iii.call({ observer: obs, payload: call.input })
  })

consumers.onMessage((subscriber, message) =>
  iii.call({ function_id: 'queue::on-message', payload: message, metadata: { subscriber } }))
```

Consumers' filters read the message as `input`. Each subscriber calls
through its observer, and `call_outcome` maps the target's result to ack,
retry or dead-letter.

### 10.5 state: `state::on-changed`

No hooks: a function observed with filters on `input.scope` and `input.key`,
with `isObserved()` as its fast path.

### 10.6 Every other event

Every other trigger type in `iii-hq/workers` (browser, github, voice,
worktree, session-manager, computer, tmux and the rest) becomes a function
whose handler returns the event, called when the event happens, and the
worker's subscriber set goes away. A worker that should do work only while something is
watching uses the worker-wide hooks:

```ts
iii.onObserverAdded(() => cdp.retain())
iii.onObserverRemoved(() => cdp.release())
```

## 11. Triggers removed, compatibility and migration

Triggers are removed from the engine, every SDK and every worker: trigger
types, `registerTrigger`, `registerTriggerType`, `unregisterTrigger`,
`unregisterTriggerType`, `TriggerHandler`, the engine's trigger registry, the
trigger wire messages (`registertriggertype`, `unregistertriggertype`,
`registertrigger`, `unregistertrigger`, `triggerregistrationresult`), the
engine builtins that register and list triggers, the trigger RBAC hook, and the
0.25 owner-delivery API (`observe.delivery`, `obs.emit`, `obs.call`). A trigger
type is an observable function; a binding is an observer.

The engine answers each removed trigger message with one `warn` log per
connection and message type, naming the replacement, and drops the frame.

| | 0.25 engine | v2 engine |
|---|---|---|
| **0.25 SDK** | as shipped | functions, `trigger` and `observe` work. A function registered with `observe.delivery: owner` is refused with `UNSUPPORTED`; trigger messages are dropped as above. Observers keep the 0.25 semantics: `on`/`deliver` are translated with a deprecation warning, and hosts get the legacy `on` (decisions 60, 61). |
| **v2 SDK** | functions that need `observe.v2` (`args_format`, `private`, `observable: false`, `onObservationMatch` or `onObservationDeliver`) stay unregistered, and the SDK logs `UNSUPPORTED` once per function; it registers them when the worker connects to an engine with `observe.v2`. Every other function, `call` and `observe` work, and the engine evaluates routed calls. Observers are sent with the legacy `on` their capture implies, with a one-time deprecation warning (decision 61). | full |

A 0.26 release candidate (rc) engine or SDK lacks `observe.capture` and behaves like the 0.25 column or row for observers: an rc SDK on a v2 engine gets the 0.25 semantics (decision 60) and its hosts get the legacy `on`; a v2 SDK on an rc engine sends the legacy `on` and warns. The user-facing matrix is in the 0.25 upgrade guide.

Migrating:

| 0.25 | v2 |
|---|---|
| `registerTrigger({ type, function_id, config, metadata })` | `iii.observe({ function_id: <the type's function>, args: config }, function_id, { metadata })` |
| `registerTriggerType(…)` + `TriggerHandler` | a function with `args_format`, `private: true` and hooks (§10) |
| `observe: { delivery: 'owner', args_format, onObserverAdded, onObserverRemoved }` | `{ args_format, private: true }`, then `.onObserverAdded(…)` / `.onObserverRemoved(…)` |
| an index from args to observers, and `obs.emit(event)` | call the function with the event; `.onObservationMatch(…)` (§10.1, §10.2) |
| `obs.call(payload)` | `.onObservationDeliver(…)` with `iii.call({ observer: obs, payload })` (§10.3, §10.4); initial state and other sends to one observer: a call of the function with `metadata: { for_observer: obs.id }` (§4.7) |
| a handler that refuses calls | a handler that returns the event, and `private: true` |
| `observe: { allow: false }` | `{ observable: false }` |
| `iii.trigger(request)` | `iii.call(request)` |
| `iii trigger <fn>` | `iii call <fn>` |

Trigger types and the functions that replace them:

| Trigger type | Function | Args |
|---|---|---|
| `http` | `http::on-request` | `{ method, path, middleware_function_ids?, public_webhook? }` |
| `cron` | `cron::on-tick` | `{ expression }` |
| `database::row-changed` | `database::on-row-changed` | `{ db, table?, ops? }` |
| `durable:subscriber` | `queue::on-message` | `{ topic, max_retries?, backoff_ms?, queue_config?, group? }` |
| `subscribe` | `publish`, observed with a filter on `input.topic` (the pubsub worker's function, which the engine's stream bridge calls and observes) | none |
| `state` | `state::on-changed` | none; filters on `input.scope`, `input.key` |
| `log`, `trace` | `observability::on-log`, `observability::on-span` | none |
| `configuration` | `configuration::on-updated` | none |
| `engine::functions-available`, `engine::workers-available` | `engine::on-functions-changed`, `engine::on-workers-changed` | none |
| `stream`, `stream:join`, `stream:leave` | `stream::on-changed`, `stream::on-join`, `stream::on-leave` | none; filters on `input.stream_name`, `input.group_id` |
| — | `engine::on-observers-changed` (new) | none |

Every other trigger type `T` of a worker `W` becomes `W::on-<event>`, listed
in that worker's README.

## 12. Guarantees

The 0.25 guarantees (§6 there) hold, with these:

- **Completeness.** An observer becomes `active` after its `onObserverAdded`
  hooks have resolved, so its database trigger or cron job exists before the
  first call it should see. A hook set late is caught up and logged (§4.3).
- **Setup and teardown pair up.** Every resolved `onObserverAdded` is matched
  by exactly one `onObserverRemoved` at the same level (§4.3).
- **Delivery.** iii's delivery is at-most-once, with drops counted per
  function and reason. A function that calls targets itself delivers as its
  `onObservationDeliver` does: one call per HTTP request; retries and dead letters
  per queue subscriber.
- **Filters.** iii's delivery applies the observers' capture and filters. An
  `onObservationDeliver` hook applies them with `obs.matches(call)`.
- **Hooks once.** A function has one host per namespace, so each observer's
  hooks run once per host registration (§7).

## 13. Performance budget

Measured in phase 2 on a Rust host at 5k calls/s, and set for Node after the
phase 2 baseline.

| Scenario | Budget |
|---|---|
| Call, no observers | one atomic load, no allocation, 0 frames |
| Function matched by keys, observers on other keys (`isObserved(call)` false) | one hash lookup per call key, no allocation |
| Matching by keys, 1 matching observer among 10,000 | ≤ 4 hash lookups + one filter evaluation + 1 report item |
| iii's delivery, 10 observers, none matching | < 5 µs (compiled filters) |
| Routed call, observed | 0 extra frames (the engine evaluates with what it holds; a match hook's ids on `invocationresult`) |
| Routed call, `n` observers each filtering on its own value of one path, 1 matching | one index lookup + one filter evaluation, whatever `n` |
| Event source (handler returns its input), observed | the event serialized once |
| Local call to a private function | no copy of input or result when nothing reads the input after the handler; one copy of the input when a match or deliver hook, a filter or a `capture` reads it (a Rust handler typed on `serde_json::Value`; one typed on its own struct also costs the serde conversion of its input and result) |
| Call through an observer | one routed invocation |

## 14. Execution plan

1. **Engine.** `observe.v2` (§9), `private`, routed delivery by the host,
   `output_is_input`, and the removal of triggers and owner delivery (§11).
   *Done when* the engine suite passes with the host delivering routed and
   local calls, 1M unobserved calls send zero frames, an event source sends
   each event once, a private function refuses calls from another connection,
   a new host takes over a function's observers once its host left, and no
   trigger code remains.
2. **SDKs: Rust, Node, browser, Python, Go.** The three hooks at both levels,
   `onObservationMatch` (predicate and keys), `onObservationDeliver`,
   `isObserved(call)`, calls through an observer, `call` with
   `trigger` as its alias, `private`, the string shorthand, the
   unregistered-id warning, refusal on engines without `observe.v2`, and no
   trigger API. *Done when* each SDK's suite passes, including tests for hook
   order at both levels, rejection unwinding, one removal per accepted
   observer, hooks one at a time per function, catch-up and its warning, and
   key indexing under add and remove.
3. **CLI.** `iii call`, with `iii trigger` and `iii t` as its aliases.
4. **Workers.** database, cron, http and queue (§10), then every other trigger
   type and every binding in `iii-hq/workers`. *Done when* each worker's suite
   passes against the v2 engine and SDKs and no trigger code remains.
5. **Docs.** The consumer page opens with `iii.observe('a', 'b')` and `call`;
   the provider page is the hooks table in §1 and the four workers; READMEs,
   skills and agent docs use `call` and observers.
6. **Verification.** Unit, integration and cross-SDK suites; engine benches;
   load tests against §13.

## 15. Release steps

These changes follow the publication of 0.26.0. Each one needs a published
release, tag or crate, so it lands after the release.

1. **SDK fixtures.** In `sdk/fixtures/config-test.yaml` the state, http,
   pubsub, cron and queue workers move to `0.26.0`, and pubsub moves to
   `0.26.0` in `sdk/fixtures/config-bridge.yaml` and
   `sdk/fixtures/config-bridge-backend.yaml`. Local runs of these fixtures
   start those packages. The SDK CI jobs build the same five workers from the
   `iii-hq/workers` commit in `sdk/fixtures/workers-ref`
   (`scripts/ci/sdk-test-workers.sh`), and `workers-ref` moves to the
   `iii-hq/workers` commit that lands the v2 workers.
2. **Workers Cargo.lock files.** Each of these projects in `iii-hq/workers`
   asks for `iii-sdk = "=0.26.0"`, and its Cargo.lock re-locks to the
   published 0.26.0 crates so that `--locked` builds resolve. The lockfiles of
   cron, database, github, http, queue, state, storage and tmux pin 0.25.0;
   the others pin 0.24.6.

   ```text
   a2ui acp ade approval-gate bridge browser canvas code-runner codex
   computer context-manager crates/config-client crates/console-ui
   crates/judge-provider crates/native-ui crates/provider-integration-testkit
   cron database devin document email eval fp github grok harness http ide
   iii-directory image-resize ios-simulator judge judge-clef judge-decider
   judge-laya judge-openai judge-semif judge-typesafe kanban llm-router lsp
   mcp memory memory-consolidate pdf provider-anthropic provider-claude-code
   provider-command-code provider-deepseek provider-elevenlabs
   provider-github-copilot provider-kimi provider-llamacpp provider-openai
   provider-openai-codex provider-opencode-go provider-openrouter
   provider-sarvam provider-xai provider-zai pubsub queue quick-tunnel
   rbac-proxy sandbox-code-runner secrets security-scan sentinel
   session-manager slack state storage stories tailscale telegram-bot tmux
   voice web workers-dev workflow worktree
   ```

3. **Workers JavaScript lockfiles.** The root `pnpm-lock.yaml`, the
   `pnpm-lock.yaml` of claude-code, cursor, onboarding, opencode, opengantry,
   openwiki, pi and vscode, and the `package-lock.json` of
   `image-resize/example` and of the e2e harnesses
   (`<worker>/tests/e2e/workers/harness`) in browser, code-runner, database,
   ide, rbac-proxy and storage re-lock to the published 0.26.0 packages.
4. **hermes.** `hermes/Dockerfile` downloads the CLI from the `iii/v0.26.0`
   release and checks the sha256 of its amd64 and arm64 archives;
   `hermes/uv.lock` re-locks iii-sdk and iii-helpers to 0.26.0.
5. **whatsapp.** Once the Go SDK tag `sdk/packages/go/iii/v0.26.0` exists,
   `GOWORK=off go mod tidy` in `whatsapp/` adds the SDK's lines to
   `whatsapp/go.sum`.
6. **deepwork kit.** `kits/deepwork/iii.kit.yaml` sets its harness,
   iii-directory, state, kanban and ide ranges to the first releases of those
   workers built on 0.26.0.
7. **Templates.** The edits to the synced template files in `iii-hq/workers`
   (the files listed in `template/upstream/sync.json`, under
   `template/agents/` and `template/skills/harness/`) go to `iii/harness/` in
   the `iii-hq/templates` repo, and `sync.json` records that commit.

## 16. Decisions

1. **Observer hooks run at both levels.** The worker's and the function's
   `onObserverAdded` both run, worker first; removal runs in reverse. Setup
   and teardown pair up per level.
2. **Matching and delivering are separate hooks.** `onObservationMatch` answers
   "does this observer want this call?" and leaves delivery to iii.
   `onObservationDeliver` takes delivery over and decides what the caller gets
   back. Both are per function.
3. **Hooks are methods, descriptions are options.** What the engine needs
   (`args_format`, `private`, `observable`, formats) is an option of
   `registerFunction`. What the worker does is a hook on the client, by
   function id or for all its functions, or on the `FunctionRef`.
4. **Args belong to the worker, filters to iii.** Args set things up and
   choose observers in `onObservationMatch`. Filters select calls; iii's delivery and
   `obs.matches` apply them.
5. **Filters run where the call is.** One evaluation per call: in the engine
   for a call it routes, which holds its input, output, caller and metadata;
   in the worker for a call it makes to its own function. A match hook's
   choice for a routed call rides the result frame (decision 55).
6. **Observers observe the handler's return value,** and `response_format`
   describes it. `onObservationDeliver` decides what the caller gets back; iii's
   delivery gives it the same value.
7. **Calling through an observer is a call.** The engine checks the
   host and applies the observer's policy; the payload goes as given.
8. **One host per function.** Hooks run once per observer; another
   instance is refused the function.
9. **`private` is general,** and a worker's own calls to a private function
   pass values by reference.
10. **`call` is the verb.** Every SDK and the CLI invoke functions with
    `call`; `trigger` is its alias. Triggers as a concept are gone: events are
    functions, bindings are observers.

## 17. Open questions

- **Key functions in the engine.** Matching by keys runs in the host. If the engine
  should prune activations for hosts without `observe.v2`, the keys would
  need a declarative form. No current worker needs it.
- **High availability for a function's host.** A second instance is refused
  the function and does not retry, so failover is a restart of the host
  (decision 21). A design that keeps a function hosted across a host's
  failure or a rolling deploy is left for later.
- **R2: replacing an `added` hook while observers are active.** Setting an
  `added` hook again re-runs the new hook on every active observer in Rust
  (`sdk/packages/rust/iii/src/hooks.rs:775-779`, `set_added` bumps a
  generation; `observable.rs:1826` selects members whose last run is not that
  generation) and Go (`sdk/packages/go/iii/hooks.go:185-186` and `:211-212`
  bump `hookGen`; `observable.go:702-723`, `catchUp`, compares `addedGen`).
  Node (`sdk/packages/node/iii/src/observable.ts:516`, level state `bare`) and
  Python (`sdk/packages/python/iii/src/iii/observable.py:1063`, `level not in
  obs._setup`) catch up only observers that had no hook, so a replacement
  never reaches observers the old hook already set up. In Rust and Go the
  `removed` of the old hook never runs for those observers (`hooks.go:225`
  and `:234` overwrite it), so state the old `added` created leaks. §4.3 says
  a hook set with active observers is caught up but not what a replacement
  does. The same program therefore behaves differently per SDK. Options:
  (a) Node and Python re-run on replacement and all four run the old
  `removed` first; (b) Rust and Go catch up only observers with no hook, and
  the spec says a replacement applies to observers added later; (c) setting a
  hook twice is an error. Recommendation: (b), since it matches the two SDKs
  with the simpler state and never runs `added` twice on one observer.
- **N1: no SDK settles observers on shutdown.** `shutdown` and the fatal path
  do not dispose observers or settle handles: Node
  (`sdk/packages/node/iii/src/iii.ts:1493`, `shutdown`; fatal path `:1942`),
  Rust (`sdk/packages/rust/iii/src/iii.rs:2208`, `shutdown`, and `:2241`,
  `shutdown_async`), Python (`sdk/packages/python/iii/src/iii/iii.py:713`,
  `shutdown`, and `:766`, `shutdown_async`) and Go
  (`sdk/packages/go/iii/client.go:1890`, `Close`, `:1910`, `Shutdown`, and
  `:1651`, `failFatally`). `onObserverRemoved` never runs for the worker's own
  observers, and `handle.ready()` on a pending handle never resolves, so a
  caller awaiting it hangs past shutdown. Needs a decision because a hook that
  runs during shutdown can block it. Options: (a) reject pending `ready()`
  with a shutdown error and leave hooks alone; (b) also run `removed` for each
  active observer under a bounded timeout; (c) document that shutdown skips
  hooks. Options (a) and (c) leave `onObserverRemoved` unrun for accepted
  observers, which §4.3 ("runs exactly once for every accepted observer") and
  §12 (setup and teardown pair up) promise, so either one adds shutdown as an
  exception to both. Recommendation: (a) first, with that exception written
  into §4.3 and §12, and (b) once a worker needs the cleanup.
- **C2: a 0.25 trigger-provider worker on a 0.26 engine gets no answer.**
  Decision 5 and §11 settle what the engine does with a removed trigger frame:
  it logs one `warn` per connection and message type naming the replacement,
  and drops the frame (`engine/src/engine/mod.rs:159-178` lists the removed
  messages, `:2960-2991` drops them in `undecodable_frame`). A 0.25 worker
  (http, cron or queue pinned at 0.25) gets nothing back, so it believes it
  registered, and its routes and schedules do not run; the warn is in the
  engine log only. The open part is whether the worker should hear about it.
  Options: (a) also answer with an error frame the 0.25 SDK decodes and
  surfaces, if one exists; (b) close the connection on the first removed
  frame, which is loud but stops that worker's functions as well, against
  the §11 row "functions, `trigger` and `observe` work"; (c) keep decision 5
  as it is, with the upgrading guide naming the log line. Recommendation: (a)
  if a decodable reply exists, else (c); (b) reverses decision 5 and the §11
  compatibility row.
- **E2: `engine::on-functions-changed` is not filtered per session.**
  `functions_changed_payload` (`engine/src/workers/engine_fn/mod.rs:713-729`,
  emitted at `:1171`) sends the whole function registry to every observer,
  while `engine::functions::list` keeps the rows the session may see
  (`session_allows_function`, `:1290`). The 0.25 source
  `engine::functions-available` sends the same payload. The exposure needs
  RBAC to allow the source explicitly for a session. The other engine sources
  differ: `engine::on-workers-changed` emits small deltas (for example
  `{event, worker_id}` at `:1601`), `engine::on-observers-changed` emits
  per-observer state, and `observability::on-log` carries records of every
  worker, and its per-session filtering is not checked yet. Options:
  (a) filter the payload per receiving session; (b) keep the payload and
  document that granting the source grants the registry; (c) send ids only.
  Recommendation: (a), reusing `session_allows_function`.
- **N2/R7: hook-queue acks are not bound to the connection epoch.** Node
  (`sdk/packages/node/iii/src/observable.ts:653` and `:901` call
  `sendAck`, which `iii.ts:442` sends on the current connection), Python
  (`sdk/packages/python/iii/src/iii/iii.py:441`, `send_ack`) and Rust
  (`sdk/packages/rust/iii/src/observable.rs:1512`, `send_ack`) send an ack
  from the hook queue on whatever connection is current, while Go drops it
  when the connection is gone (`sdk/packages/go/iii/observe.go:591-594`,
  `sendOnEpoch`). The engine accepts an ack when the owner is the connection
  and `revision >= announced` (`engine/src/observer/owner.rs:1537`, in
  `observer_ack` at `:1517`), but revisions are in memory and restart after
  an engine restart, so an ack for an older epoch can match a new, lower
  announced revision and be accepted for an observer it did not set up.
  Options: (a) bind acks to the epoch in the three SDKs, as Go does;
  (b) persist a per-engine epoch in the announce and check it in the ack.
  Recommendation: (a), the contract is already in Go and needs no protocol
  change.
- **Review of 01/11: three low findings, not fixed for 0.26.0-rc.1.**
  - *Another connection's disposal replaces a tombstone.* Tombstones are
    keyed by observer id alone (`engine/src/observer/mod.rs:311`), and
    `remember_tombstone` (`lifecycle.rs:1359`) overwrites. If A's observer
    `x` (`max_fires: 1`) is disposed and A drops, and B then creates and
    loses its own `x` before A reattaches, A's replay finds no tombstone and
    recreates `x` with its counters at zero, so it fires again. Needs B to
    pick A's id. Option: key tombstones by connection and id.
  - *Observer ids are visible across connections.* A call that names
    another connection's observer in `activation.observer_id` is refused
    with `NOT_FUNCTION_OWNER` naming the observed function
    (`check_observer_call`, `dispatch.rs:1633`), and an `observe` of a held
    id gets `OBSERVER_ID_CONFLICT`. Neither reveals state or target. Option:
    answer both without naming the function to a connection that may not
    see it.
  - *Two reattaches with one token, inside a slow registration hook.* The
    reattach that loses the race can still mark the observer connected
    after its hook answers, so the host may activate it under the newer
    session before that session's hook decides (a denial disposes it
    then). Needs the same worker to reconnect twice while a hook takes
    over 5 s. Option: check that the observer still belongs to the
    reattaching connection before the final update.
