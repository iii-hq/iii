/**
 * The host side of observe (v2 §4): per-function observer state, the
 * observer hooks of the worker and of the function, the `Observer` object
 * handed to them, matching (the key index, and the index of the filters'
 * equality conditions), and the delivery of each call of a hosted function.
 */
import { InvocationError, ObserveRejection } from './errors'
import { type CompiledFilter, compileFilter, type FilterDoc, FilterIndex } from './filter'
import type { CallerWire, ErrorBody, ObserverInfoWire } from './iii-types'
import type {
  AddedHook,
  Call,
  Capture,
  DeliverHook,
  Filter,
  Key,
  MatchHook,
  MatchKeys,
  ObserveReason,
  Observer,
  RemovedHook,
} from './observe-types'
import { observerFires } from './observe-wire'
import type { Reporter, ReportInit, ReportValues } from './reporter'

/** An observer hook still running after this is `OWNER_TIMEOUT`. */
export const OBSERVE_HOOK_TIMEOUT_MS = 30_000

/** The hooks that apply to one function: the worker's, and its own. */
export type FunctionHooks = {
  workerAdded?: AddedHook
  workerRemoved?: RemovedHook
  added?: AddedHook
  removed?: RemovedHook
  match?: MatchHook
  deliver?: DeliverHook
}

export interface ObserveHost {
  sendAck(ack: {
    function_id: string
    namespace?: string
    id: string
    revision: number
    error?: { code: string; message: string }
  }): void
  readonly reporter: Reporter
  /** The hooks set for `functionId` now: they are read when they run, so a hook set later applies. */
  hooks(functionId: string): FunctionHooks
  logError(message: string, error?: unknown): void
  logWarn(message: string): void
  hookTimeoutMs(): number
  /** The engine advertised `observe.v2`: report items may carry `output_is_input`. */
  observeV2(): boolean
}

/** A hook level: the worker's hooks (every function it hosts) or the function's own. */
type Level = 'worker' | 'fn'

/**
 * Where an observer stands at one level: `none` (not set up there, or torn
 * down), `bare` (set up while the level had no `onObserverAdded`), `hooked`
 * (its `onObserverAdded` resolved). A level that is set up is torn down
 * exactly once, by its `onObserverRemoved`; for an observer that is not
 * accepted, only its `hooked` levels are (`unwind`).
 */
type LevelState = 'none' | 'bare' | 'hooked'

type HookOutcome =
  | { ok: true }
  | { ok: false; code: string; message: string; timedOut: boolean; late: Promise<unknown> }

function sameJson(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b)
}

/** Whether `obs` is served with the view `info` announces: its filters, target, capture and the outcomes that fire it. */
function sameView(obs: ObserverImpl, info: ObserverInfoWire): boolean {
  const fires = observerFires(info)
  return (
    obs.target === info.target &&
    obs.firesOnSuccess === fires.onSuccess &&
    obs.firesOnError === fires.onError &&
    sameJson(obs.capture, info.capture) &&
    sameJson(obs.filters, info.filters)
  )
}

function rejectionBody(error: unknown): { code: string; message: string } {
  if (error instanceof ObserveRejection) return { code: error.code, message: error.message }
  return { code: 'OBSERVE_REJECTED', message: error instanceof Error ? error.message : String(error) }
}

/**
 * The error a handler's failure becomes, the same on the local and the remote
 * path: an {@link InvocationError} (thrown by the handler, or a call it made
 * that failed, rethrown) keeps its code, message and stacktrace; anything else
 * is `invocation_failed`. The Go and Rust SDKs do the same. A code or message
 * that is not a string is not kept: the engine could not decode the answer.
 */
export function handlerErrorBody(error: unknown): ErrorBody {
  if (error instanceof InvocationError && typeof error.code === 'string' && typeof error.message === 'string') {
    const prefix = `${error.code}: `
    return {
      code: error.code,
      message: error.message.startsWith(prefix) ? error.message.slice(prefix.length) : error.message,
      stacktrace: typeof error.stacktrace === 'string' ? error.stacktrace : undefined,
    }
  }
  const isError = error instanceof Error
  return {
    code: 'invocation_failed',
    message: isError ? error.message : String(error),
    stacktrace: isError ? error.stack : undefined,
  }
}

/**
 * The error a deliver hook's failure becomes: an {@link ObserveRejection}
 * keeps its code and message; anything else is a handler failure
 * ({@link handlerErrorBody}).
 */
export function deliverErrorBody(error: unknown): ErrorBody {
  if (error instanceof ObserveRejection) return { code: error.code, message: error.message }
  return handlerErrorBody(error)
}

/**
 * Whether two copies of a value hold the same JSON data: primitives, arrays
 * and plain objects, compared member by member in one walk. Any other object
 * (a `Date`, a class instance, a channel reader) is the same only as itself,
 * and so is an object the walk reaches twice (a shared member or a cycle).
 * A local call compares the handler's copy of its input with the copy the
 * delivery took when the call started.
 */
export function sameData(a: unknown, b: unknown): boolean {
  const left: unknown[] = [a]
  const right: unknown[] = [b]
  const seen = new Set<object>()
  while (left.length > 0) {
    const x = left.pop()
    const y = right.pop()
    if (x === y || (Number.isNaN(x) && Number.isNaN(y))) continue
    if (x === null || y === null || typeof x !== 'object' || typeof y !== 'object' || seen.has(x)) return false
    seen.add(x)
    if (Array.isArray(x)) {
      if (!Array.isArray(y) || x.length !== y.length) return false
      for (let i = 0; i < x.length; i++) {
        left.push(x[i])
        right.push(y[i])
      }
      continue
    }
    if (Array.isArray(y) || !isPlainObject(x) || !isPlainObject(y)) return false
    const keys = Object.keys(x)
    if (keys.length !== Object.keys(y).length) return false
    for (const key of keys) {
      if (!Object.prototype.hasOwnProperty.call(y, key)) return false
      left.push(x[key])
      right.push(y[key])
    }
  }
  return true
}

function isPlainObject(value: object): value is Record<string, unknown> {
  const proto = Object.getPrototypeOf(value)
  return proto === Object.prototype || proto === null
}

/** What filters read from a call; a call without `status` reads as a successful one. */
function filterDoc(call: Partial<Call>): FilterDoc {
  const doc: FilterDoc = { input: call.input, caller: call.caller, metadata: call.metadata }
  if (call.status === 'error') doc.error = call.error
  else doc.output = call.output
  return doc
}

/**
 * The caller a report item carries: the engine sets `worker_id`, `worker_name`,
 * `namespace` and `context` itself, so they are left out (a `parent` keeps its
 * own ids and namespace).
 * Nothing for a call made outside any handler.
 */
function reportCaller(caller: CallerWire | undefined): CallerWire | undefined {
  if (!caller) return undefined
  const { worker_id: _, worker_name: __, namespace: ___, context: ____, ...rest } = caller
  return Object.keys(rest).length > 0 ? rest : undefined
}

/** The key functions of a match hook given as keys, if it is one. */
function matchKeysOf(hook: MatchHook | undefined): MatchKeys | undefined {
  return hook !== undefined && typeof hook !== 'function' ? hook : undefined
}

function keyList(keys: Key): readonly string[] {
  return typeof keys === 'string' ? [keys] : keys
}

/** The `Observer` a host receives. Its identity is stable while the observer lives. */
export class ObserverImpl implements Observer {
  readonly id: string
  readonly function_id: string
  args: Record<string, unknown>
  filters: Filter
  target: string
  capture: Capture[]
  /** @internal */
  filter: CompiledFilter
  /**
   * @internal A call that succeeded fires it: computed once per view it is
   * announced with (the view's `fires_on`, else the legacy `on`), and read by
   * every delivery instead of its capture.
   */
  firesOnSuccess = true
  /** @internal A call that failed fires it (as {@link firesOnSuccess}). */
  firesOnError = false
  /** @internal The revision it was acked with (echoed by a late rejection). */
  revision: number
  /** @internal In the active set: delivery reaches it. */
  active = false
  /** @internal When it last joined the active set (`FunctionObservers.activations`). */
  activatedSeq = 0
  /**
   * @internal The host's late rejection (`obs.reject`). It survives a
   * reconnect: a replayed set that lists the observer is acked with it again,
   * and only a fresh `observeradded` reactivates the observer.
   */
  rejection?: ObserveReason
  /** @internal Its `onObserverAdded` hooks are running: a `reject()` now is applied by the add, not sent. */
  adding = false
  /** @internal Where it stands at each hook level. */
  readonly levels: Record<Level, LevelState> = { worker: 'none', fn: 'none' }
  /** @internal The keys it is filed under (`onObservationMatch` by keys), computed once. */
  keys?: readonly string[]
  private acceptance: 'pending' | 'accepted' | ObserveReason = 'pending'
  private waiters?: { resolve: () => void; reject: (error: ObserveRejection) => void }[]

  constructor(
    private readonly owner: FunctionObservers,
    info: ObserverInfoWire,
    filter: CompiledFilter,
    revision: number,
  ) {
    this.id = info.id
    this.function_id = owner.functionId
    this.args = info.args
    this.filters = info.filters
    this.target = info.target
    this.capture = info.capture as Capture[]
    this.filter = filter
    this.revision = revision
    this.setFires(info)
  }

  private setFires(info: ObserverInfoWire): void {
    const fires = observerFires(info)
    this.firesOnSuccess = fires.onSuccess
    this.firesOnError = fires.onError
  }

  /** @internal Takes the engine's current view of a kept observer. */
  update(info: ObserverInfoWire, filter: CompiledFilter): void {
    this.filters = info.filters
    this.filter = filter
    this.target = info.target
    this.capture = info.capture as Capture[]
    this.setFires(info)
  }

  matches(call: Partial<Call>): boolean {
    return (call.status !== 'error' ? this.firesOnSuccess : this.firesOnError) && this.filter.matches(filterDoc(call))
  }

  accepted(): Promise<void> {
    const state = this.acceptance
    if (state === 'accepted') return Promise.resolve()
    if (state !== 'pending') return Promise.reject(new ObserveRejection(state.code, state.message))
    return new Promise<void>((resolve, reject) => {
      this.waiters ??= []
      this.waiters.push({ resolve, reject })
    })
  }

  reject(code: string, message: string): void {
    this.owner.reject(this, code, message)
  }

  /** @internal Acked (`accepted`) or never to be: settles `accepted()`, once. */
  settleAcceptance(outcome: 'accepted' | ObserveReason): void {
    if (this.acceptance !== 'pending') return
    this.acceptance = outcome
    const waiters = this.waiters ?? []
    this.waiters = undefined
    for (const waiter of waiters) {
      if (outcome === 'accepted') waiter.resolve()
      else waiter.reject(new ObserveRejection(outcome.code, outcome.message))
    }
  }

  toJSON(): Record<string, unknown> {
    return {
      id: this.id,
      function_id: this.function_id,
      args: this.args,
      filters: this.filters,
      target: this.target,
      capture: this.capture,
    }
  }
}

/**
 * One registered function's observers, as the engine pushed them
 * (`functionregistered`, `observeradded`, `observerremoved`). Hooks run one
 * at a time, in the order the engine announced the observers.
 */
export class FunctionObservers {
  /** `functionregistered` arrived (cleared by a refusal). */
  confirmed = false
  /** The connection (`epoch`) whose `functionregistered` set was acked: its reports may go out. */
  confirmedEpoch = -1
  /** In-process dispatch: `functionregistered.local_dispatch` ∧ the `localDispatch` option. Survives a disconnect. */
  localDispatch = false
  /** The connection (`epoch`) whose `functionregistered` last decided {@link localDispatch}. */
  localDispatchEpoch = -1
  /** The namespace the engine registered the function in. */
  namespace?: string
  /** The highest revision received on this connection. */
  revision = -1
  /** Every observer the hooks set up, until it is removed. */
  private readonly known = new Map<string, ObserverImpl>()
  /** The active observers: one reference, swapped on change; `isObserved()` reads its length. */
  compiled: readonly ObserverImpl[] = []
  /**
   * Bumped each time an observer joins the active set. A call reads it with
   * `compiled` when it starts, so matching by keys, which reads the live
   * index, skips the observers that joined after the call started.
   */
  activations = 0
  private queue: Promise<void> = Promise.resolve()
  private disposed = false
  /** Bumped on every release (conflict, unregister): an add whose hooks span one is undone. */
  private releases = 0
  /**
   * The connection (`epoch`) on which the engine refused the function
   * (`FUNCTION_NAMESPACE_CONFLICT`). On that connection a flush treats its
   * reports as gone (INACTIVE), also those of a call that was already
   * running. On a later connection the replayed registration may be accepted,
   * so its reports wait for the answer; `functionregistered` clears it.
   * (An unregistered function is gone because it left the function map.)
   */
  releasedEpoch?: number
  /** The key functions the index is built for: the function's match hook, when it is given as keys. */
  private matchKeys?: MatchKeys
  /** Matching by keys: the active observers by key. */
  private index?: Map<string, Set<ObserverImpl>>
  /**
   * The active observers by their filters' equality conditions, in the order
   * they joined the active set (decision 55). It changes with `compiled`, in
   * the same step, and with the filters of a held observer served a new view.
   */
  private readonly filterIndex = new FilterIndex<ObserverImpl>()
  /** A match hook threw: logged once per function. */
  private matchFailureLogged = false

  constructor(
    readonly functionId: string,
    private readonly localDispatchOption: boolean,
    private readonly hasHandler: boolean,
    private readonly host: ObserveHost,
  ) {
    this.matchChanged()
  }

  get reporter(): Reporter {
    return this.host.reporter
  }

  /** @internal */
  observeV2(): boolean {
    return this.host.observeV2()
  }

  /**
   * Whether a call would reach anyone. Without a call: any active observer
   * (one load). With a call, on a function matched by keys: an observer filed
   * under one of its keys (one lookup per key). Otherwise the call is not read.
   */
  isObserved(call?: Partial<Call>): boolean {
    if (this.compiled.length === 0) return false
    const keys = this.matchKeys
    const index = this.index
    if (call === undefined || !keys || !index) return true
    for (const key of this.callKeys(keys, call as Call)) {
      if (index.has(key)) return true
    }
    return false
  }

  /**
   * The observers of the call's snapshot that want `call` (`onObservationMatch`):
   * all of `snapshot` without a match hook, those of it the predicate accepts,
   * or those filed under one of the call's keys that joined the active set no
   * later than `activations` (the count when the call started), each once. A
   * match hook that throws matches nothing.
   */
  matching(call: Call, snapshot: readonly ObserverImpl[], activations: number): readonly ObserverImpl[] {
    const hook = this.host.hooks(this.functionId).match
    if (hook === undefined) return snapshot
    if (typeof hook === 'function') {
      return snapshot.filter((obs) => {
        try {
          return hook(obs, call) === true
        } catch (error) {
          this.matchFailed(error)
          return false
        }
      })
    }
    const index = this.index
    if (this.matchKeys !== hook || !index) return []
    const found = new Set<ObserverImpl>()
    for (const key of this.callKeys(hook, call)) {
      const filed = index.get(key)
      if (!filed) continue
      for (const obs of filed) if (obs.activatedSeq <= activations) found.add(obs)
    }
    return [...found]
  }

  /** The function has a match hook (`onObservationMatch`) now. */
  hasMatchHook(): boolean {
    return this.host.hooks(this.functionId).match !== undefined
  }

  /**
   * The active observers whose capture fires on a call that succeeded (`ok`) or
   * failed and whose filters match `doc`, in the order of `compiled`. Matched
   * through the index of their filters' equality conditions when it narrows
   * them (`FilterIndex.narrows`): the call evaluates the filters of the
   * observers the index does not rule out. Otherwise each observer of
   * `compiled` is evaluated in order, which costs less and yields the same
   * observers in the same order.
   */
  selectActive(doc: FilterDoc, ok: boolean): ObserverImpl[] {
    const index = this.filterIndex
    if (ok) {
      if (!index.narrows) return this.compiled.filter((obs) => obs.firesOnSuccess && obs.filter.matches(doc))
      return index.matches(doc, (obs) => obs.firesOnSuccess)
    }
    if (!index.narrows) return this.compiled.filter((obs) => obs.firesOnError && obs.filter.matches(doc))
    return index.matches(doc, (obs) => obs.firesOnError)
  }

  observers(): readonly Observer[] {
    return [...this.compiled]
  }

  /** `functionregistered`: always accepted; replaces the set (§4.2). */
  onFunctionRegistered(
    msg: { namespace: string; revision: number; local_dispatch: boolean; observers: ObserverInfoWire[] },
    epoch: number,
  ): void {
    if (this.disposed) return
    this.confirmed = true
    this.releasedEpoch = undefined
    this.localDispatch = msg.local_dispatch && this.localDispatchOption && this.hasHandler
    this.localDispatchEpoch = epoch
    this.namespace = msg.namespace
    this.revision = msg.revision
    const releases = this.releases
    this.enqueue(async () => {
      try {
        // Released after it arrived: the function is not this worker's, and its set is not applied.
        if (this.releases === releases) await this.applySet(msg.observers, msg.revision, msg.namespace)
      } finally {
        // Reports held across a reconnect go out only now, after the acks: the
        // engine drops an item whose observer is still pending (INACTIVE).
        // Also when the diff failed: the engine confirmed the function.
        this.confirmedEpoch = epoch
        this.host.reporter.flush()
      }
    })
  }

  onObserverAdded(msg: { namespace: string; revision: number; observer: ObserverInfoWire }): void {
    if (this.disposed || msg.revision <= this.revision) return
    this.revision = msg.revision
    const releases = this.releases
    this.enqueue(async () => {
      // Released (refused, withdrawn, unregistered) since it arrived: the
      // function is not this worker's. No hook runs, no ack goes out.
      if (this.disposed || this.releases !== releases || this.releasedEpoch !== undefined) return
      const held = this.known.get(msg.observer.id)
      if (held && this.reack(held, msg.observer, msg.revision, msg.namespace, false)) return
      // New, with other args, or rejected late: a fresh observer (the one held is removed first).
      if (held) await this.remove(held.id)
      await this.add(msg.observer, msg.revision, msg.namespace)
    })
  }

  onObserverRemoved(msg: { revision: number; id: string }): void {
    if (this.disposed || msg.revision <= this.revision) return
    this.revision = msg.revision
    this.enqueue(() => this.remove(msg.id))
  }

  /**
   * The engine refused the function (`registrationrejected`), or it no
   * longer holds it here: no local dispatch, no observers, and its held
   * reports are discarded (they could never be confirmed, and would starve
   * other functions of buffer).
   */
  onRegistrationRejected(epoch: number): void {
    this.confirmed = false
    this.confirmedEpoch = -1
    this.localDispatch = false
    this.releasedEpoch = epoch
    this.releases++
    this.host.reporter.discard(this.functionId)
    this.dropAll()
  }

  /** The function was unregistered. */
  dispose(): void {
    this.disposed = true
    this.onRegistrationRejected(-1)
  }

  /**
   * An `onObserverAdded` was set at `level` (the worker's, or this
   * function's): the active observers that were set up without one there are
   * caught up. It runs for each of them, in the hook queue; a throw
   * late-rejects that observer. One warning names the function and how many
   * observers were active without the hook.
   */
  catchUp(level: Level): void {
    if (this.disposed) return
    this.enqueue(async () => {
      const behind = this.compiled.filter((obs) => obs.levels[level] === 'bare')
      if (behind.length === 0) return
      this.host.logWarn(
        `onObserverAdded was set for ${this.functionId} while ${behind.length} observer(s) were active without it; it runs for each of them now`,
      )
      for (const obs of behind) {
        const hook = this.addedHook(level)
        if (!hook) return
        if (!obs.active || obs.levels[level] !== 'bare') continue
        const outcome = await this.runHook(() => hook(obs))
        if (outcome.ok) {
          obs.levels[level] = 'hooked'
          continue
        }
        // Not set up at this level: its teardown is for the other one.
        obs.levels[level] = 'none'
        if (outcome.timedOut) this.undoLate(outcome.late, obs, level)
        this.reject(obs, outcome.code, outcome.message)
      }
    })
  }

  /**
   * The function's match hook was set or removed (decision 45). Matching by
   * keys rebuilds the index from the active observers; an observer whose keys
   * cannot be computed is late-rejected.
   */
  matchChanged(): void {
    const keys = matchKeysOf(this.host.hooks(this.functionId).match)
    if (keys === this.matchKeys) return
    this.matchKeys = keys
    this.index = keys ? new Map() : undefined
    for (const obs of this.known.values()) obs.keys = undefined
    for (const obs of this.compiled) {
      const failure = this.prepareKeys(obs)
      if (failure) this.reject(obs, failure.code, failure.message)
      else this.file(obs)
    }
  }

  /** The keys of a call; a key function that throws gives none. */
  private callKeys(keys: MatchKeys, call: Call): readonly string[] {
    try {
      return keyList(keys.call(call))
    } catch (error) {
      this.matchFailed(error)
      return []
    }
  }

  private matchFailed(error: unknown): void {
    if (this.matchFailureLogged) return
    this.matchFailureLogged = true
    this.host.logError(`onObservationMatch of ${this.functionId} threw; the call matches no observer`, error)
  }

  /**
   * Stops delivery at once, then removes every observer through the hook
   * queue, after the adds queued before it (which undo themselves: `add`).
   */
  private dropAll(): void {
    for (const obs of this.compiled) this.deactivate(obs)
    this.enqueue(async () => {
      for (const id of [...this.known.keys()]) await this.remove(id)
    })
  }

  private enqueue(task: () => Promise<void>): void {
    this.queue = this.queue.then(task).catch((error) => {
      this.host.logError(`Observer hook failed for ${this.functionId}`, error)
    })
  }

  private addedHook(level: Level): AddedHook | undefined {
    const hooks = this.host.hooks(this.functionId)
    return level === 'worker' ? hooks.workerAdded : hooks.added
  }

  private removedHook(level: Level): RemovedHook | undefined {
    const hooks = this.host.hooks(this.functionId)
    return level === 'worker' ? hooks.workerRemoved : hooks.removed
  }

  private activate(obs: ObserverImpl): void {
    if (obs.active) return
    obs.active = true
    obs.activatedSeq = ++this.activations
    this.compiled = [...this.compiled, obs]
    this.filterIndex.insert(obs, obs.filter, obs.activatedSeq)
    this.file(obs)
  }

  private deactivate(obs: ObserverImpl): void {
    if (!obs.active) return
    obs.active = false
    this.compiled = this.compiled.filter((o) => o !== obs)
    this.filterIndex.remove(obs)
    this.unfile(obs)
  }

  /** Computes the keys `obs` is filed under, once, when the function is matched by keys. */
  private prepareKeys(obs: ObserverImpl): ObserveReason | undefined {
    const keys = this.matchKeys
    if (!keys || obs.keys) return undefined
    try {
      obs.keys = [...new Set(keyList(keys.observer(obs)))]
      return undefined
    } catch (error) {
      return {
        code: 'OBSERVE_REJECTED',
        message: `the keys of observer ${obs.id} of ${this.functionId} could not be computed: ${error instanceof Error ? error.message : String(error)}`,
      }
    }
  }

  private file(obs: ObserverImpl): void {
    const index = this.index
    if (!index || !obs.keys) return
    for (const key of obs.keys) {
      const filed = index.get(key)
      if (filed) filed.add(obs)
      else index.set(key, new Set([obs]))
    }
  }

  private unfile(obs: ObserverImpl): void {
    const index = this.index
    if (!index || !obs.keys) return
    for (const key of obs.keys) {
      const filed = index.get(key)
      if (!filed) continue
      filed.delete(obs)
      if (filed.size === 0) index.delete(key)
    }
  }

  private ack(info: { id: string }, revision: number, namespace: string, error?: { code: string; message: string }) {
    this.host.sendAck({ function_id: this.functionId, namespace, id: info.id, revision, ...(error ? { error } : {}) })
  }

  /**
   * Diffs the engine's full set against what this SDK holds: the ones it no
   * longer lists are removed, the ones it holds are acked again
   * ({@link FunctionObservers.reack}), and the others are added.
   */
  private async applySet(list: ObserverInfoWire[], revision: number, namespace: string): Promise<void> {
    const incoming = new Set(list.map((o) => o.id))
    for (const id of [...this.known.keys()]) {
      if (!incoming.has(id)) await this.remove(id)
    }
    for (const info of list) {
      const held = this.known.get(info.id)
      if (held && this.reack(held, info, revision, namespace, true)) continue
      // New, or with other args: removed, then added as a new observer.
      if (held) await this.remove(info.id)
      await this.add(info, revision, namespace)
    }
  }

  /**
   * Acks again, at `revision` and without running any hook, an observer this
   * SDK holds that the engine announced again (decision 44): one with the
   * same args, served from now on with the filters, target and capture
   * it was announced with (its keys computed again when they changed), or,
   * when `listed` by `functionregistered`, one rejected late, whose rejection
   * is sent again. `false` for an observer to add as a new one after removing
   * the one held: other args, a late rejection announced by `observeradded`,
   * or a view this SDK cannot serve (filters that do not compile, keys that
   * throw).
   */
  private reack(
    held: ObserverImpl,
    info: ObserverInfoWire,
    revision: number,
    namespace: string,
    listed: boolean,
  ): boolean {
    if (held.rejection) {
      if (!listed) return false
      held.revision = revision
      this.ack(info, revision, namespace, held.rejection)
      return true
    }
    if (!sameJson(held.args, info.args)) return false
    if (!sameView(held, info)) {
      let filter = held.filter
      if (!sameJson(held.filters, info.filters)) {
        try {
          filter = compileFilter(info.filters, { trusted: true })
        } catch {
          return false
        }
      }
      const keys = this.viewKeys(held, info, filter)
      if (keys === null) return false
      // Filed again under the keys and the filters of the view it is served with.
      if (held.active) this.unfile(held)
      held.update(info, filter)
      if (keys !== undefined) held.keys = keys
      if (held.active) {
        this.file(held)
        this.filterIndex.insert(held, held.filter, held.activatedSeq)
      }
    }
    held.revision = revision
    this.ack(info, revision, namespace)
    return true
  }

  /**
   * The keys `held` is filed under once it takes the view `info` (with
   * `filter`), on a function matched by keys: computed on a copy, so a key
   * function that throws (`null`) leaves `held` as it was. `undefined` when
   * the function is not matched by keys.
   */
  private viewKeys(
    held: ObserverImpl,
    info: ObserverInfoWire,
    filter: CompiledFilter,
  ): readonly string[] | null | undefined {
    const keys = this.matchKeys
    if (!keys) return undefined
    const view: ObserverImpl = Object.assign(Object.create(Object.getPrototypeOf(held)), held)
    view.update(info, filter)
    try {
      return [...new Set(keyList(keys.observer(view)))]
    } catch {
      return null
    }
  }

  /** handleAdded (§4.3): the hooks of both levels, then the active set, then the ack. */
  private async add(info: ObserverInfoWire, revision: number, namespace: string): Promise<void> {
    // Refused or unregistered since this add was queued: nothing to add, nothing to ack.
    if (this.disposed || this.releasedEpoch !== undefined) return
    const releases = this.releases
    let filter: CompiledFilter
    try {
      filter = compileFilter(info.filters, { trusted: true })
    } catch (error) {
      this.ack(info, revision, namespace, { code: 'INVALID_FILTER', message: (error as Error).message })
      return
    }
    const obs = new ObserverImpl(this, info, filter, revision)
    obs.adding = true
    const failure = await this.setUp(obs)
    obs.adding = false
    if (failure) {
      this.ack(info, revision, namespace, failure)
      obs.settleAcceptance(failure)
      return
    }
    // Released while the hooks ran: undo what they did; no success ack, not active.
    if (this.disposed || this.releases !== releases) {
      await this.unwind(obs)
      obs.settleAcceptance({
        code: 'OBSERVER_NOT_ACTIVE',
        message: `${this.functionId} was released before observer ${obs.id} was accepted`,
      })
      return
    }
    this.known.set(obs.id, obs)
    // Rejected (`obs.reject`) while its hooks were still running: the rejection wins.
    const rejection = obs.rejection ?? this.prepareKeys(obs)
    if (rejection) {
      obs.rejection = rejection
      this.ack(info, revision, namespace, rejection)
      obs.settleAcceptance(rejection)
      await this.unwind(obs)
      return
    }
    // In the active set before the ack: the first call after `active` is delivered to it.
    this.activate(obs)
    this.ack(info, revision, namespace)
    obs.settleAcceptance('accepted')
  }

  /**
   * Runs `onObserverAdded` of the worker, then of the function. When one
   * fails, the levels whose `onObserverAdded` resolved are torn down, and the
   * rejection is returned.
   */
  private async setUp(obs: ObserverImpl): Promise<ObserveReason | undefined> {
    for (const level of ['worker', 'fn'] as const) {
      const hook = this.addedHook(level)
      if (!hook) {
        obs.levels[level] = 'bare'
        continue
      }
      const outcome = await this.runHook(() => hook(obs))
      if (!outcome.ok) {
        if (outcome.timedOut) this.undoLate(outcome.late, obs, level)
        await this.unwind(obs)
        return { code: outcome.code, message: outcome.message }
      }
      obs.levels[level] = 'hooked'
    }
    return undefined
  }

  /**
   * Undoes the setup of an observer that is not accepted: `onObserverRemoved`
   * runs only at the levels whose `onObserverAdded` resolved (§4.3), never at
   * a level set up without one.
   */
  private async unwind(obs: ObserverImpl): Promise<void> {
    for (const level of ['worker', 'fn'] as const) {
      if (obs.levels[level] === 'bare') obs.levels[level] = 'none'
    }
    await this.tearDown(obs)
  }

  /** Runs `onObserverRemoved` of the function, then of the worker, for each level set up, once. */
  private async tearDown(obs: ObserverImpl): Promise<void> {
    for (const level of ['fn', 'worker'] as const) {
      if (obs.levels[level] === 'none') continue
      obs.levels[level] = 'none'
      await this.runRemoved(obs, level)
    }
  }

  /** A timed-out `onObserverAdded` that resolves later is undone by its level's `onObserverRemoved`. */
  private undoLate(late: Promise<unknown>, obs: ObserverImpl, level: Level): void {
    late.then(
      () => this.enqueue(() => this.runRemoved(obs, level)),
      () => undefined, // it failed after all: nothing was set up
    )
  }

  private async remove(id: string): Promise<void> {
    const obs = this.known.get(id)
    if (!obs) return
    this.known.delete(id)
    this.deactivate(obs)
    await this.tearDown(obs)
  }

  private async runRemoved(obs: ObserverImpl, level: Level): Promise<void> {
    const hook = this.removedHook(level)
    if (!hook) return
    const outcome = await this.runHook(() => hook(obs))
    if (!outcome.ok) {
      this.host.logError(`onObserverRemoved failed for observer ${obs.id} of ${this.functionId}: ${outcome.message}`)
    }
  }

  private async runHook(fn: () => void | Promise<void>): Promise<HookOutcome> {
    const run = Promise.resolve().then(fn)
    let timer: ReturnType<typeof setTimeout> | undefined
    const timeoutMs = this.host.hookTimeoutMs()
    const timeout = new Promise<'timeout'>((resolve) => {
      timer = setTimeout(() => resolve('timeout'), timeoutMs)
      timer.unref?.()
    })
    try {
      const result = await Promise.race([run.then(() => 'done' as const), timeout])
      if (result === 'timeout') {
        return {
          ok: false,
          code: 'OWNER_TIMEOUT',
          message: `observer hook of ${this.functionId} still running after ${timeoutMs}ms`,
          timedOut: true,
          late: run,
        }
      }
      return { ok: true }
    } catch (error) {
      return { ok: false, ...rejectionBody(error), timedOut: false, late: run }
    } finally {
      if (timer) clearTimeout(timer)
    }
  }

  /** @internal Late rejection (`obs.reject`, a failed catch-up): inactive at once, then torn down. */
  reject(obs: ObserverImpl, code: string, message: string): void {
    if (obs.adding) {
      // The add acks with it once the hooks return.
      obs.rejection = { code, message }
      return
    }
    if (this.known.get(obs.id) !== obs || obs.rejection) return
    // Kept on the observer: if this ack is lost with the connection, the
    // replayed set gets it again (`keep`).
    obs.rejection = { code, message }
    this.deactivate(obs)
    this.host.sendAck({
      function_id: this.functionId,
      namespace: this.namespace,
      id: obs.id,
      revision: obs.revision,
      error: { code, message },
    })
    this.enqueue(() => this.tearDown(obs))
  }
}

/** What one call of a hosted function is delivered from (v2 §4.4). */
export type DeliveryInit = {
  /** The handler's call: its input and outcome. */
  call: Call
  /** What the handler threw, when `call.status` is `error`. */
  thrown?: unknown
  /** The function's active observers when the call started. */
  snapshot: readonly ObserverImpl[]
  /** The function's `activations` when the call started, read with `snapshot`. */
  activations: number
  started_at_ms: number
  /** How long the handler ran. */
  duration_ms: number
  observe_depth: number
  traceparent?: string
  baggage?: string
  /**
   * A routed call: the engine evaluates its observers' capture and filters, and
   * its answer says how it is delivered (`matched`, `delivered`); a local
   * call is delivered here and reported.
   */
  routed: boolean
}

/**
 * The delivery of one call (v2 §4.4–§4.6, decisions 20, 36, 38, 45, 55): the
 * observers are matched (`onObservationMatch`), then the function's
 * `onObservationDeliver` delivers the call itself, or iii delivers it to the
 * matched observers whose capture and filters accept it. For a local call the
 * host evaluates capture and filters and reports the observers delivered in
 * one report item. For a routed call the engine evaluates them: the answer
 * carries the observers the match hook matched (`matched`), or says that
 * the deliver hook delivered the call (`delivered`), or neither for a
 * function with no match hook and no deliver hook.
 */
export class Delivery {
  /** A routed call's answer: the ids of the observers its match hook matched, before capture and filters. */
  matched?: readonly string[]
  /** A routed call's answer: its deliver hook delivered it. */
  delivered = false

  constructor(
    private readonly owner: FunctionObservers,
    private readonly init: DeliveryInit,
  ) {}

  /** Resolves to what the caller gets back, or rejects with what it gets thrown. */
  async run(deliver: DeliverHook | undefined): Promise<unknown> {
    const { call, snapshot, activations, thrown, routed } = this.init
    const matched = this.owner.matching(call, snapshot, activations)
    if (deliver !== undefined) {
      // Its answer, whatever the hook returns or throws.
      if (routed) this.delivered = true
      return deliver(call, matched)
    }
    if (routed) {
      if (this.owner.hasMatchHook()) this.matched = matched.map((obs) => obs.id)
    } else {
      const selected = this.select(call, matched)
      if (selected.length > 0) this.owner.reporter.push(this.item(call, selected))
    }
    if (call.status === 'error') throw thrown
    return call.output
  }

  /**
   * The error body a call answers with for `error`: the handler's own, or
   * what the deliver hook threw ({@link deliverErrorBody}).
   */
  errorBody(error: unknown): ErrorBody {
    const { call, thrown } = this.init
    return error === thrown && call.error ? call.error : deliverErrorBody(error)
  }

  /**
   * The matched observers whose capture and filters accept `call`, in the order
   * of `matched`. Without a match hook `matched` is the call's snapshot; while
   * it is also the active set (no observer joined or left since the call
   * started), {@link FunctionObservers.selectActive} selects them, through
   * the index of the filters' equality conditions when it narrows them.
   * Otherwise each matched observer's filters are evaluated.
   */
  private select(call: Call, matched: readonly ObserverImpl[]): ObserverImpl[] {
    const ok = call.status !== 'error'
    const doc = filterDoc(call)
    if (matched === this.init.snapshot && matched === this.owner.compiled) return this.owner.selectActive(doc, ok)
    return matched.filter((obs) => (ok ? obs.firesOnSuccess : obs.firesOnError) && obs.filter.matches(doc))
  }

  /** The report item of a local call delivered to `selected`. */
  private item(call: Call, selected: readonly ObserverImpl[]): ReportInit {
    const init = this.init
    const captures = new Set<string>()
    for (const obs of selected) for (const c of obs.capture) captures.add(c)
    const ok = call.status !== 'error'
    const values: ReportValues = { input: call.input }
    if (ok) values.output = call.output
    else values.error = call.error
    const caller = reportCaller(call.caller)
    if (caller !== undefined) values.caller = caller
    if (call.metadata !== undefined) values.metadata = call.metadata
    return {
      function_id: this.owner.functionId,
      namespace: this.owner.namespace,
      invocation_id: call.invocation_id,
      matched: selected.map((obs) => obs.id),
      status: ok ? 'success' : 'error',
      values,
      captures,
      output_is_input: ok && call.output === call.input && this.owner.observeV2(),
      started_at_ms: init.started_at_ms,
      duration_ms: init.duration_ms,
      observe_depth: init.observe_depth,
      traceparent: init.traceparent,
      baggage: init.baggage,
    }
  }
}
