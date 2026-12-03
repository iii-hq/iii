import { AsyncLocalStorage } from 'node:async_hooks'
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
  return storage.run(ctx, fn)
}

/** The clients of this process: each one that was made and did not shut down. */
const clients = new Set<IIIClient>()

export function addClient(client: IIIClient): void {
  clients.add(client)
}

export function removeClient(client: IIIClient): void {
  clients.delete(client)
}

/**
 * The client of the place where the caller runs. Generated bindings call it,
 * so a binding takes no client.
 *
 * 1. In a handler: the client that runs it.
 * 2. Out of a handler, when the process has one client: that client.
 * 3. Out of a handler, when the process has more than one: an error. The SDK
 *    does not pick one; pass the client to the call.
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
  const ofHandler = storage.getStore()?.client
  if (ofHandler) return ofHandler
  if (clients.size === 1) return clients.values().next().value as IIIClient
  throw new Error(
    clients.size === 0
      ? 'this process has no iii client: call registerWorker first'
      : `this process has ${clients.size} iii clients and no handler runs here: pass the client to the call`,
  )
}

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
