/**
 * `fn`: the registration call for a handler defined at module level, before
 * any client exists.
 *
 * The process keeps the definitions. Every client registers each of them when
 * it is made, and a definition made while clients exist registers on each of
 * them. The list is on `globalThis`, so every copy of the SDK in the process
 * shares it, as it shares the clients (`invocation-context.ts`).
 */
import { refuseBound } from './fx-env'
import { programDir } from './interface'
import { liveClients } from './invocation-context'
import { findManifest, type Manifest, WORKER_FILE } from './manifest'
import type { MatchHook } from './observe-types'
import { tracePayloadsRule } from './trace-payloads'
import type { FunctionRef, IIIClient, RegisterFunctionOptions, RemoteFunctionHandler } from './types'

/** Options of {@link fn}: the options of `registerFunction`, and the id of the function. */
export type FnOptions = RegisterFunctionOptions & {
  /**
   * The function's id. Without it, `fn` infers `<worker name>::<handler name>`:
   * the top-level `name` of the nearest `iii.worker.yaml` at or above the
   * program's folder, and the `name` of the handler. Required when one of them
   * is missing or is not a part of a function id (`[A-Za-z0-9_-]+`): an
   * anonymous handler, no manifest, a worker name with a `.`.
   */
  function_id?: string
}

/** A part of a function id: the worker name, or the handler name. */
const ID_PART = /^[A-Za-z0-9_-]+$/

/**
 * A definition of the process. The shape is a contract between copies of the
 * SDK: `register` registers the definition on a client, and `forget` drops a
 * client that shut down.
 */
type Definition = { readonly id: string; register(client: IIIClient): void; forget(client: IIIClient): void }

const DEFINITIONS: unique symbol = Symbol.for('iii-sdk.fn-definitions')

type Shared = typeof globalThis & { [DEFINITIONS]?: Map<string, Definition> }

const global_ = globalThis as Shared
global_[DEFINITIONS] ??= new Map()
const definitions = global_[DEFINITIONS]

/**
 * Registers every definition of the process on a client that is being made.
 * A definition that the client refuses goes to `failed`, and the others still
 * register: the client is made in any case.
 */
export function registerDefinitions(client: IIIClient, failed: (id: string, error: unknown) => void): void {
  for (const definition of definitions.values()) {
    try {
      definition.register(client)
    } catch (error) {
      failed(definition.id, error)
    }
  }
}

/** Drops a client that shut down from every definition of the process. */
export function forgetDefinitions(client: IIIClient): void {
  for (const definition of definitions.values()) definition.forget(client)
}

/** The manifest of the program's folder, read once per folder. */
let manifestCache: { dir: string | undefined; manifest: Manifest | undefined } | undefined

function manifestOf(dir: string | undefined): Manifest | undefined {
  if (manifestCache === undefined || manifestCache.dir !== dir) {
    manifestCache = { dir, manifest: findManifest(dir) }
  }
  return manifestCache.manifest
}

function idRequired(reason: string, handlerName: string): Error {
  const example = `<worker>::${ID_PART.test(handlerName) ? handlerName : '<name>'}`
  return new Error(`fn: ${reason}; pass the id: fn(handler, { function_id: '${example}' })`)
}

/** `<worker name>::<handler name>`, or an error that asks for `function_id`. */
function inferId(handler: RemoteFunctionHandler): string {
  const name = handler.name
  if (name === '') throw idRequired('the handler has no name (an anonymous function)', name)
  if (!ID_PART.test(name)) {
    throw idRequired(`the handler name \`${name}\` is not a part of a function id ([A-Za-z0-9_-])`, name)
  }
  const dir = programDir()
  const manifest = manifestOf(dir)
  if (manifest === undefined) throw idRequired(`no ${WORKER_FILE} at or above ${dir ?? 'the program'}`, name)
  const worker = manifest.name
  if (worker === undefined || worker === '') throw idRequired(`${manifest.path} has no top-level \`name\``, name)
  if (worker.includes('.')) throw idRequired(`the worker name \`${worker}\` of ${manifest.path} has a \`.\``, name)
  if (!ID_PART.test(worker)) {
    throw idRequired(`the worker name \`${worker}\` of ${manifest.path} is not a part of a function id`, name)
  }
  return `${worker}::${name}`
}

/**
 * Defines a function at module level: the same registration as
 * {@link IIIClient.registerFunction}, sent by every client of the process.
 * A client registers the function when it is made, and the clients that exist
 * register it now. The id is `options.function_id`, or
 * `<worker name>::<handler name>` (see {@link FnOptions.function_id}); a
 * definition that cannot infer it throws here.
 *
 * A second definition of an id, or a registration call with the id of a
 * definition, throws as a second registration call does.
 *
 * @param handler - The handler. Its `name` is the second part of the inferred id.
 * @param options - Optional {@link FnOptions}: the options of `registerFunction`, and `function_id`.
 * @returns A {@link FunctionRef} for every client: its hooks apply to each
 *   client, now and later, and `unregister()` removes the definition.
 *
 * @example
 * ```typescript
 * import { fn, registerWorker } from 'iii-sdk'
 *
 * async function create(order: { sku: string; qty: number }) {
 *   return { ...order, total: order.qty * 10 }
 * }
 *
 * // In the worker `orders` (`name: orders` in iii.worker.yaml): `orders::create`.
 * fn(create, { description: 'Price an order' })
 *
 * const worker = registerWorker()
 * ```
 *
 * A tool that renames functions changes the inferred id: esbuild without
 * `keepNames` renames `function create` to `create2` beside a binding named
 * `create` (`const create = fn(async function create …)`).
 */
// biome-ignore lint/suspicious/noExplicitAny: the handler's types default to any so untyped handlers type-check
export function fn<I = any, O = any>(handler: RemoteFunctionHandler<I, O>, options?: FnOptions): FunctionRef<I, O> {
  if (typeof handler !== 'function') throw new TypeError('fn: the handler must be a function')
  const { function_id, tracePayloads, ...given } = options ?? {}
  if (function_id !== undefined && (typeof function_id !== 'string' || function_id.trim() === '')) {
    throw new Error('fn: function_id must be a non-empty string')
  }
  const id = function_id ?? inferId(handler)
  if (definitions.has(id)) throw new Error(`function id already registered: ${id}`)
  refuseBound((options as { bound?: unknown } | undefined)?.bound)
  tracePayloadsRule(tracePayloads) // refuses a wrong value here, not in a client made later
  // A copy, as the registration call takes it: options that are not JSON fail
  // here, not in a client made later.
  let registration: RegisterFunctionOptions
  try {
    registration = JSON.parse(JSON.stringify(given)) as RegisterFunctionOptions
    // Apart from the copy: a predicate is not JSON, and the copy would drop it.
    if (tracePayloads !== undefined) registration.tracePayloads = tracePayloads
  } catch (error) {
    throw new TypeError(`fn: the options of ${id} are not JSON: ${error instanceof Error ? error.message : error}`)
  }

  // `toJSON` of the options can add a key too.
  refuseBound((registration as { bound?: unknown }).bound)

  // The registration of each client, until the client shuts down.
  const refs = new Map<IIIClient, FunctionRef<I, O>>()
  // The hooks set on the returned ref, for the clients made later too.
  const hooks = new Map<string, (ref: FunctionRef<I, O>) => void>()
  const live = (): FunctionRef<I, O>[] => {
    const clients = liveClients()
    return [...refs].filter(([client]) => clients.has(client)).map(([, ref]) => ref)
  }
  const register = (client: IIIClient): void => {
    const ref = client.registerFunction<I, O>(id, handler, registration)
    refs.set(client, ref)
    for (const apply of hooks.values()) apply(ref)
  }
  const hook = (kind: string, apply: (ref: FunctionRef<I, O>) => void): FunctionRef<I, O> => {
    hooks.set(kind, apply)
    for (const ref of live()) apply(ref)
    return functionRef
  }
  const definition: Definition = { id, register, forget: (client) => refs.delete(client) }

  const functionRef: FunctionRef<I, O> = {
    id,
    onObserverAdded: (h) => hook('added', (ref) => ref.onObserverAdded(h)),
    onObserverRemoved: (h) => hook('removed', (ref) => ref.onObserverRemoved(h)),
    onObservationMatch: (h: MatchHook<I, O> | null) => hook('match', (ref) => ref.onObservationMatch(h)),
    onObservationDeliver: (h) => hook('deliver', (ref) => ref.onObservationDeliver(h)),
    observers: () => live().flatMap((ref) => ref.observers()),
    isObserved: (call) => live().some((ref) => ref.isObserved(call)),
    unregister: () => {
      if (definitions.get(id) === definition) definitions.delete(id)
      for (const ref of live()) ref.unregister()
      refs.clear()
    },
  }

  try {
    for (const client of liveClients()) register(client)
  } catch (error) {
    // A client refused the id: the definition is not made, on any client.
    for (const ref of refs.values()) ref.unregister()
    throw error
  }
  definitions.set(id, definition)
  return functionRef
}
