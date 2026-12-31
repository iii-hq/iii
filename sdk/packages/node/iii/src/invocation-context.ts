import { AsyncLocalStorage } from 'node:async_hooks'
import type { Span } from '@opentelemetry/api'
import type { ActivationWire, CallerWire } from './iii-types'
import type { InvocationContext } from './observe-types'
import type { IIIClient } from './types'

/**
 * The invocation a handler runs in. Set around every handler and its
 * function's deliver hook, remote (`InvokeFunction`) and local (in-process
 * dispatch), and read by outgoing calls (`caller`, `observe_depth`).
 */
export type ActiveInvocation = {
  function_id: string
  invocation_id: string
  caller?: CallerWire
  activation?: ActivationWire
  observe_depth: number
  /** Validated W3C parent to forward when no OpenTelemetry propagator is installed. */
  traceParent?: { header: string; span?: Span }
  /** How many local calls deep this invocation is (0 for one that came over the wire). */
  localDepth?: number
  /** The client that runs the handler. */
  client?: IIIClient
}

/** A local call nested deeper than this goes to the engine instead, so recursion cannot overflow the stack. */
export const MAX_LOCAL_DEPTH = 64

const storage = new AsyncLocalStorage<ActiveInvocation>()

export function currentContext(): ActiveInvocation | undefined {
  return storage.getStore()
}

export function runInContext<T>(ctx: ActiveInvocation, fn: () => T): T {
  const { client } = ctx
  return client ? shared.handler.run(client, () => storage.run(ctx, fn)) : storage.run(ctx, fn)
}

/**
 * What every copy of the SDK in the process shares through `globalThis`: the
 * clients made and not shut down, and the client of the running handler. So
 * `currentClient` gives the same answer in each copy.
 */
type SharedClients = { clients: Set<IIIClient>; handler: AsyncLocalStorage<IIIClient> }

const SHARED_CLIENTS: unique symbol = Symbol.for('iii-sdk.clients')
const CURRENT_CLIENT: unique symbol = Symbol.for('iii-sdk.current-client')

type Shared = typeof globalThis & { [SHARED_CLIENTS]?: SharedClients; [CURRENT_CLIENT]?: () => IIIClient }

const global_ = globalThis as Shared
global_[SHARED_CLIENTS] ??= { clients: new Set(), handler: new AsyncLocalStorage() }
const shared = global_[SHARED_CLIENTS]

/** A client enters the clients of the process when it is made. */
export function addClient(client: IIIClient): void {
  shared.clients.add(client)
}

/** A client leaves the clients of the process at its shutdown. */
export function removeClient(client: IIIClient): void {
  shared.clients.delete(client)
}

/** The clients of the process: made and not shut down, in every copy of the SDK. */
export function liveClients(): ReadonlySet<IIIClient> {
  return shared.clients
}

/**
 * The client of the place where the caller runs:
 *
 * 1. In a handler (and in the async work it starts): the client that runs it.
 * 2. Out of a handler, when the process has one client: that client.
 * 3. Else an error: the process has no client, or more than one and the SDK
 *    does not pick one. Pass the client to the call.
 *
 * A client is of the process from `registerWorker` until its `shutdown`. The
 * shutdown takes it out of step 2 only: a handler of it that still runs keeps
 * it in step 1.
 *
 * The function is also at `globalThis[Symbol.for('iii-sdk.current-client')]`,
 * for code that does not import `iii-sdk`; every copy of the SDK in the process
 * gives the same answer.
 *
 * @example
 * ```typescript
 * import { currentClient, registerWorker } from 'iii-sdk'
 *
 * const worker = registerWorker()
 * currentClient() === worker // true: the only client of the process
 * ```
 */
export function currentClient(): IIIClient {
  const ofHandler = shared.handler.getStore()
  if (ofHandler) return ofHandler
  const { clients } = shared
  if (clients.size === 1) return clients.values().next().value as IIIClient
  throw new Error(
    clients.size === 0
      ? 'this process has no iii client: call registerWorker first'
      : `this process has ${clients.size} iii clients and no handler runs here: pass the client to the call`,
  )
}

// The first copy of the SDK in the process publishes it; a later copy keeps it.
global_[CURRENT_CLIENT] ??= currentClient

/** The public view of the current invocation. */
export function publicContext(ctx: ActiveInvocation | undefined): InvocationContext | undefined {
  if (!ctx) return undefined
  const view: InvocationContext = {
    function_id: ctx.function_id,
    invocation_id: ctx.invocation_id,
    observe_depth: ctx.observe_depth,
  }
  if (ctx.caller) view.caller = ctx.caller
  if (ctx.activation) view.activation = ctx.activation
  return view
}
