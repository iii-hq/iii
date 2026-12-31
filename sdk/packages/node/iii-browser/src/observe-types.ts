// Derived from sdk/packages/node/iii/src/observe-types.ts by scripts/sync-browser-observe.py; edit those, not this file.
/** A field an observer captures. Default `['input', 'output', 'caller']`. */
export type Capture = 'input' | 'output' | 'error' | 'caller' | 'metadata'

/**
 * An observer's lifecycle: `pending` (no host yet, waiting for the host's
 * ack, or no target yet) → `active` or `error`; `suspended` while its worker
 * or target is away; `disposed` at the end.
 */
export type ObserverState = 'pending' | 'active' | 'suspended' | 'error' | 'disposed'

/**
 * A declarative filter over `input`, `output`, `error`, `caller` and
 * `metadata`, with explicit operators only:
 * `{ 'input.amount': { $gte: 500 } }`. See the filter language reference.
 */
export type Filter = Record<string, unknown>

/** The right side of `iii.observe`: a registered function. */
export type Target = string | { function_id: string; namespace?: string }

/** The worker that observes, as the engine knew it when it announced the observer. */
export interface ObservingWorker {
  /**
   * The observing connection's id, stamped by the engine (the nil UUID for an
   * observer the engine owns). It can go stale: nothing is announced when a
   * new instance of the worker takes the observer over.
   */
  worker_id: string
  /**
   * The name the observing worker declared for itself: unique among the live
   * workers of its namespace, no proof of who it is.
   */
  worker_name?: string
  namespace: string
}

/**
 * The agent behind an observer, as the observing worker (the one that runs
 * the agent) declares it; the engine relays it unchanged. `{}` says that
 * there is one, without naming it.
 */
export interface ObserverAgent {
  /** The observing worker's own id for the agent (a session id, for example), at most 128 bytes. */
  id?: string
}

/** A state reason or an error: a machine-readable code and a message. */
export type ObserveReason = { code: string; message: string }

/**
 * Who started an invocation: the worker (`worker_id` / `worker_name`, stamped
 * by the engine), and the function and invocation the call was made from.
 */
export interface Caller {
  /** Absent on activations, whose caller is the engine (`worker_name: 'iii-engine'`). */
  worker_id?: string
  worker_name?: string
  /** The handler the call was made from; absent for top-level calls. */
  function_id?: string
  invocation_id?: string
  /** The caller of that handler, one level only. */
  parent?: Omit<Caller, 'parent'>
}

/**
 * A caller as the SDK knows it: every field may be missing (a top-level call
 * has no function; a call made before `WorkerRegistered` has no worker id).
 */
export type CallerInfo = Partial<Omit<Caller, 'parent'>> & { parent?: Partial<Omit<Caller, 'parent'>> }

/**
 * What an observer's target receives when iii delivers: the top-level
 * fields, plus whichever of the observer's `capture` apply to the outcome.
 * Fields not captured, or that do not apply, are absent.
 */
export interface Observed<I = unknown, O = unknown> {
  observer_id: string
  activation_id: string
  function_id: string
  namespace: string
  invocation_id: string
  status: 'success' | 'error'
  input?: I
  output?: O
  error?: { code: string; message: string }
  caller?: Caller
  metadata?: Record<string, unknown>
  started_at_ms: number
  duration_ms: number
}

/** The left side of `iii.observe`: what is observed. */
export interface ObserveSource {
  /** The observed function. */
  function_id: string
  /** Defaults to this worker's namespace (`engine::*` and `configuration::*` resolve to `default`). */
  namespace?: string
  /**
   * For the worker that hosts the function: what to set up and which calls
   * to deliver (a table, a cron expression, a route). The engine validates
   * them against the function's `args_format`.
   */
  args?: Record<string, unknown>
  /** Which calls reach the target, by `input`, `output`, `error`, `caller` and `metadata`; `{}` (or absent) = every call. */
  filters?: Filter
  /**
   * What the target's payload carries, and with it which outcomes fire the
   * target. Default `['input', 'output', 'caller']`.
   *
   * - `input` and `output` fire on success, `error` fires on error.
   * - `caller` and `metadata` only add to the payload: a `capture` must name
   *   at least one of `input`, `output`, `error` (`INVALID_ARGS` otherwise).
   * - `[]` fires on success, with the top-level fields only.
   *
   * So the default fires on success, `['error', 'caller']` on errors, and
   * `['input', 'error']` on both. A success's payload never has `error`, an
   * error's never has `output`.
   */
  capture?: Capture[]
}

/** The observer itself: its id, policy, metadata and agent. */
export interface ObserverOptions {
  /**
   * Default: a random UUID, stable across replays. The handle holds it until
   * it is disposed: an `observe` of an id a handle of this client holds
   * throws an {@link ObserveRejection} with code `OBSERVER_ID_CONFLICT` and
   * sends nothing.
   */
  id?: string
  /** The observer is disposed after this many activations (`MAX_FIRES`). Default: unlimited. */
  max_fires?: number
  /** The observer is disposed this many milliseconds after it is created (`EXPIRED`). Default: never. */
  expires_in_ms?: number
  /**
   * Activations running at once; further ones queue, then drop as `OVERFLOW`.
   * Default: the engine's `observers.default_max_in_flight` (64).
   */
  max_in_flight?: number
  /** Delivered as the metadata sidecar of every activation. */
  metadata?: Record<string, unknown>
  /**
   * An agent this worker runs is behind the observer. The worker that hosts
   * the function reads it as `obs.agent` and may refuse the observer; an
   * engine older than the mark drops it.
   */
  agent?: ObserverAgent
}

/** What `iii.observe` returns, synchronously. */
export interface ObserverHandle {
  readonly id: string
  readonly state: ObserverState
  /** Why the observer is in its state (`error`, `suspended`, `disposed`). */
  readonly reason?: ObserveReason
  /**
   * Resolves when the observer is `active`; rejects with an
   * {@link ObserveRejection} carrying the code when it turns `error` or
   * `disposed` first.
   */
  ready(): Promise<void>
  /**
   * Calls `listener` on every state change, in order; returns the
   * unsubscribe function. Listeners are called asynchronously (never on the
   * connection's read path), so they may call the client.
   */
  onStateChange(listener: (state: ObserverState, reason?: ObserveReason) => void): () => void
  /**
   * Removes the observer (`unobserve`). It is not replayed on reconnect.
   * After the engine refused the `observe`, it sends nothing. It resolves at
   * once in every case and awaits no answer from the engine, also when it is
   * called before the answer to the `observe` arrives.
   */
  dispose(): Promise<void>
}

/**
 * One call of a function, as its host delivers it: what the handler was
 * called with and what it returned (or threw). Observers observe `output`,
 * the handler's return value.
 */
export interface Call<I = unknown, O = unknown> {
  function_id: string
  invocation_id: string
  status: 'success' | 'error'
  input: I
  /** The handler's return value: what observers observe. */
  output?: O
  /** What the handler threw. */
  error?: { code: string; message: string; stacktrace?: string }
  /** Who made the call; absent for a call made outside any handler. */
  caller?: Caller
  metadata?: Record<string, unknown>
}

/**
 * An observer as the worker that hosts its function sees it (the hooks,
 * `FunctionRef.observers()`): its args, filters, target and capture, the
 * worker that observes and the agent behind it. The observer's metadata and
 * its policy stay with the engine.
 */
export interface Observer {
  readonly id: string
  /** The observed function (one this worker hosts). */
  readonly function_id: string
  /** The observer's args, validated against the function's `args_format` by the engine. */
  readonly args: Record<string, unknown>
  /** The observer's filters, normalized. */
  readonly filters: Filter
  /** The target function id. */
  readonly target: string
  readonly capture: Capture[]
  /**
   * The worker that observes. `worker_id` is stamped by the engine;
   * `worker_name` is what that worker calls itself. Absent from an engine
   * that cannot say.
   */
  readonly worker?: ObservingWorker
  /**
   * The agent behind the observer, as the observing worker declares it.
   * Absent when it declares none, which does not mean that a person observes.
   */
  readonly agent?: ObserverAgent
  /**
   * Whether `call` reaches this observer: its `capture` fires on the call's
   * `status` (absent reads as `'success'`) and its filters match the call.
   */
  matches(call: Partial<Call>): boolean
  /**
   * Resolves once the SDK has acked the observer. A call made after it
   * resolves reaches an active observer, so a provider sends an observer its
   * initial state from here: a call through it
   * (`iii.call({ observer: obs, payload })`), which runs its target alone
   * with the payload as given. Rejects with an
   * {@link ObserveRejection} when the observer is rejected first.
   *
   * @example
   * ```typescript
   * iii.onObserverAdded('tmux::on-changed', (obs) => {
   *   void obs
   *     .accepted()
   *     .then(() =>
   *       iii.call({
   *         observer: obs,
   *         payload: stateFor(obs.args),
   *         action: CallAction.Void(),
   *       }),
   *     )
   *     .catch(() => {
   *       // a rejected observer gets nothing
   *     })
   * })
   * ```
   */
  accepted(): Promise<void>
  /**
   * Late rejection of an active observer (e.g. after a config reload). It
   * stops receiving calls at once, its `onObserverRemoved` hooks run, and it
   * stays rejected across reconnects until the engine adds it again.
   */
  reject(code: string, message: string): void
}

/**
 * Runs when an observer of a function is added, before the SDK acks it.
 * Throw to reject the observer: an {@link ObserveRejection} sets the code,
 * anything else is `OBSERVE_REJECTED`; after 30 s it is rejected with
 * `OWNER_TIMEOUT`.
 */
export type AddedHook = (obs: Observer) => void | Promise<void>

/** Runs once for every accepted observer when it is removed. An error it throws is logged. */
export type RemovedHook = (obs: Observer) => void | Promise<void>

/** A match key, or several: an observer wants a call when they share one. */
export type Key = string | readonly string[]

/** `onObservationMatch` as a predicate: whether this observer wants this call. */
export type MatchPredicate<I = unknown, O = unknown> = (obs: Observer, call: Call<I, O>) => boolean

/**
 * `onObservationMatch` as keys: an observer wants a call when they share a key,
 * and the SDK keeps an index instead of asking every observer.
 */
export interface MatchKeys<I = unknown, O = unknown> {
  /** What this observer listens for, computed once when it is accepted. */
  observer: (obs: Observer) => Key
  /** What this call is. */
  call: (call: Call<I, O>) => Key
}

/**
 * Which observers want each call of a function (`onObservationMatch`). By
 * default every observer wants every call. A predicate is asked once per
 * observation: for every call, once for each active observer (a throw
 * counts as no match for that observer). Keys are computed
 * once per observer, when it is accepted, and once per call. The observers'
 * capture, filters and policy still apply. Setting it to `null`
 * removes it: every observer gets every call again.
 */
export type MatchHook<I = unknown, O = unknown> = MatchPredicate<I, O> | MatchKeys<I, O>

/**
 * Delivers each call of a function itself (`onObservationDeliver`): it receives
 * the call and the observers that matched it (a snapshot taken when the call
 * started), and what it returns (or throws) is what the caller gets back. A
 * thrown {@link ObserveRejection}, or the error of a call it made, reaches the
 * caller with its code; any other error as `invocation_failed`. iii delivers
 * nothing for that function; the hook calls through observers
 * (`worker.call({ observer, payload })`) and applies their filters with
 * `obs.matches(call)`. It runs inside the function's invocation, so the calls
 * it makes have that invocation as their caller.
 *
 * Browsers have no `AsyncLocalStorage`: the hook runs in the invocation's
 * scope up to its first `await`. A call it makes after one still has the
 * invocation as its caller while that invocation is the only one running on
 * the page; to be sure, read `iii.currentInvocation()` first and re-enter it
 * with `iii.withInvocation(inv, fn)`. A call through an observer is routed to
 * the observer's target either way.
 */
export type DeliverHook<I = unknown, O = unknown, R = O> = (
  call: Call<I, O>,
  observers: readonly Observer[],
) => R | Promise<R>

/**
 * The invocation the current code runs in, in every handler, remote or
 * local (`iii.currentInvocation()`).
 *
 * Browsers have no `AsyncLocalStorage`, so the SDK knows it only while the
 * handler runs synchronously: up to its first `await`. To keep it across an
 * `await`, read it first and re-enter it with `iii.withInvocation(inv, fn)`.
 */
export interface InvocationContext {
  function_id: string
  invocation_id: string
  caller?: CallerInfo
  /** Set when this invocation is the activation of an observer's target. */
  activation?: { observer_id: string; activation_id?: string }
  observe_depth: number
  /**
   * The W3C `traceparent` the invocation arrived with (or was called with,
   * for a local call). Calls made inside the handler forward it. Browser SDK
   * only: there is no OpenTelemetry context to carry it.
   */
  traceparent?: string
  /** The W3C `baggage` that came with `traceparent`. */
  baggage?: string
}
