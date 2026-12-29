import { afterEach, describe, expect, it, vi } from 'vitest'
import type { InvocationContext } from '../src/observe-types'
import type { FunctionRef, IIIClient } from '../src/types'

/** Local dispatch, the invocation context, caller propagation and iii's delivery of local calls against a fake engine (sdk.md §3, §4.3; v2 §4.4, §6). */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { registerWorker, CallAction } = await import('../src/index')
const { InvocationError } = await import('../src/errors')
const { sameData } = await import('../src/observable')
const { functionRegistered, observerInfo, settle, reportedItems } = fake

let sdk: IIIClient | undefined
afterEach(async () => {
  vi.restoreAllMocks()
  vi.useRealTimers()
  await sdk?.shutdown()
  sdk = undefined
})

function worker(opts: { namespace?: string; reporter?: object } = {}) {
  sdk = registerWorker('ws://local.test', {
    otel: { enabled: false },
    enableMetricsReporting: false,
    workerName: 'billing',
    namespace: opts.namespace,
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
    observe: { reporter: opts.reporter },
  } as never)
  return { sdk, socket: fake.lastSocket() }
}

const invokes = (socket: ReturnType<typeof fake.lastSocket>) =>
  socket.framesOf('invokefunction').filter((f) => f.function_id !== 'engine::workers::register')

describe('the local path: when call() runs in-process (sdk.md §3)', () => {
  it('runs a confirmed function in-process and puts nothing on the wire', async () => {
    const { sdk, socket } = worker()
    const handler = vi.fn(async (input: { n: number }) => ({ doubled: input.n * 2 }))
    sdk.registerFunction('math::double', handler)
    socket.open()
    socket.deliver(functionRegistered('math::double'))
    socket.clear()
    await expect(sdk.call({ function_id: 'math::double', payload: { n: 21 } })).resolves.toEqual({ doubled: 42 })
    expect(handler).toHaveBeenCalledTimes(1)
    expect(socket.sent).toHaveLength(0)
  })

  it.each([
    ['not confirmed yet', { confirm: false }],
    ['local_dispatch: false from the engine', { localDispatch: false }],
    ['the localDispatch: false option', { option: false }],
    ['another namespace', { namespace: 'other' }],
    ["action 'enqueue'", { enqueue: true }],
    ["dispatch: 'remote'", { remote: true }],
  ] as const)('goes to the engine when %s', async (_name, c: Record<string, unknown>) => {
    const { sdk, socket } = worker()
    const handler = vi.fn(async () => 'local')
    sdk.registerFunction('math::double', handler, c.option === false ? { localDispatch: false } : undefined)
    socket.open()
    if (c.confirm !== false) {
      socket.deliver(functionRegistered('math::double', [], { local_dispatch: c.localDispatch !== false }))
    }
    socket.clear()
    void sdk
      .call({
        function_id: 'math::double',
        payload: {},
        timeoutMs: 20,
        namespace: c.namespace as string | undefined,
        action: c.enqueue ? CallAction.Enqueue({ queue: 'q' }) : undefined,
        dispatch: c.remote ? 'remote' : undefined,
      })
      .catch(() => undefined)
    expect(invokes(socket)).toHaveLength(1)
    expect(invokes(socket)[0]).not.toHaveProperty('dispatch')
    expect(handler).not.toHaveBeenCalled()
  })

  it('stays local for the namespace the function registered in, named or not', async () => {
    const { sdk, socket } = worker({ namespace: 'orders' })
    const handler = vi.fn(async () => 'local')
    sdk.registerFunction('orders::archive', handler)
    socket.open()
    socket.deliver(functionRegistered('orders::archive', [], { namespace: 'orders' }))
    socket.clear()
    await sdk.call({ function_id: 'orders::archive', payload: {} })
    await sdk.call({ function_id: 'orders::archive', payload: {}, namespace: 'orders' })
    expect(handler).toHaveBeenCalledTimes(2)
    expect(socket.sent).toHaveLength(0)
  })

  it('a local call nested more than 64 local calls deep goes to the engine', async () => {
    const { sdk, socket } = worker()
    let local = 0
    sdk.registerFunction('rec::down', async (n: number): Promise<number> => {
      local++
      return n === 0 ? 0 : sdk.call({ function_id: 'rec::down', payload: n - 1 })
    })
    socket.open()
    socket.deliver(functionRegistered('rec::down'))
    socket.clear()
    const result = sdk.call({ function_id: 'rec::down', payload: 100 })
    await settle()
    expect(local).toBe(64)
    const [remote] = invokes(socket)
    expect(remote).toMatchObject({ function_id: 'rec::down', data: 36 })
    socket.deliver({
      type: 'invocationresult',
      invocation_id: remote.invocation_id,
      function_id: 'rec::down',
      result: 0,
    })
    await expect(result).resolves.toBe(0)
  })

  it('never runs an HTTP-invoked function locally', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('ext::lambda', { url: 'https://example.invalid' })
    socket.open()
    socket.deliver(functionRegistered('ext::lambda'))
    socket.clear()
    void sdk.call({ function_id: 'ext::lambda', payload: {}, timeoutMs: 20 }).catch(() => undefined)
    expect(invokes(socket)).toHaveLength(1)
  })

  it('void runs locally, fire-and-forget', async () => {
    const { sdk, socket } = worker()
    let release!: () => void
    const ran = vi.fn()
    sdk.registerFunction('jobs::run', async () => {
      await new Promise<void>((r) => {
        release = r
      })
      ran()
    })
    socket.open()
    socket.deliver(functionRegistered('jobs::run'))
    socket.clear()
    await expect(
      sdk.call({ function_id: 'jobs::run', payload: {}, action: CallAction.Void() }),
    ).resolves.toBeUndefined()
    expect(ran).not.toHaveBeenCalled()
    release()
    await settle()
    expect(ran).toHaveBeenCalledTimes(1)
    expect(socket.sent).toHaveLength(0)
  })

  it('keeps serving locally while disconnected (local dispatch survives a disconnect)', async () => {
    vi.useFakeTimers()
    const { sdk, socket } = worker()
    sdk.registerFunction('math::double', async (n: number) => n * 2)
    socket.open()
    socket.deliver(functionRegistered('math::double'))
    socket.drop()
    await expect(sdk.call({ function_id: 'math::double', payload: 4 })).resolves.toBe(8)
  })
})

describe('a new connection decides local dispatch anew: calls wait for it', () => {
  /** A worker back on a new connection, which has not confirmed `math::double` yet. */
  async function reconnected(features?: string[] | 'legacy') {
    fake.fakeClock()
    const { sdk, socket } = worker()
    const handler = vi.fn(async (input: { n: number }) => input.n * 2)
    const ref = sdk.registerFunction('math::double', handler)
    socket.open()
    socket.deliver(functionRegistered('math::double'))
    socket.drop()
    await fake.elapse(20)
    const next = fake.lastSocket()
    expect(next).not.toBe(socket)
    next.open(features ?? null)
    return { sdk, ref, next, handler }
  }

  it('runs in-process once the new connection confirmed it, with the payload as it was passed', async () => {
    const { sdk, next, handler } = await reconnected()
    const payload = { n: 21 }
    const call = sdk.call({ function_id: 'math::double', payload })
    payload.n = 0
    await settle()
    expect(handler).not.toHaveBeenCalled()
    next.deliver(functionRegistered('math::double'))
    await expect(call).resolves.toBe(42)
    expect(invokes(next)).toHaveLength(0)
  })

  it('goes to the engine when the new connection has no local dispatch', async () => {
    const { sdk, next, handler } = await reconnected()
    const call = sdk.call({ function_id: 'math::double', payload: { n: 21 } })
    await settle()
    expect(invokes(next)).toHaveLength(0)
    next.deliver(functionRegistered('math::double', [], { local_dispatch: false }))
    await settle()
    const [sent] = invokes(next)
    expect(sent).toMatchObject({ function_id: 'math::double', data: { n: 21 } })
    next.deliver({
      type: 'invocationresult',
      invocation_id: sent?.invocation_id,
      function_id: 'math::double',
      result: 1,
    })
    await expect(call).resolves.toBe(1)
    expect(handler).not.toHaveBeenCalled()
  })

  it.each([
    [
      'refuses the function',
      (next: ReturnType<typeof fake.lastSocket>) =>
        next.deliver({
          type: 'registrationrejected',
          code: 'FUNCTION_NAMESPACE_CONFLICT',
          namespace: 'default',
          function_id: 'math::double',
          owner_worker_id: 'other',
        }),
    ],
    [
      'has no observe.v1',
      (next: ReturnType<typeof fake.lastSocket>) => next.deliver({ type: 'workerregistered', worker_id: 'worker-2' }),
    ],
  ])('goes to the engine when it %s', async (_name, answer) => {
    const { sdk, next, handler } = await reconnected()
    void sdk.call({ function_id: 'math::double', payload: { n: 21 } }).catch(() => undefined)
    await settle()
    answer(next)
    await settle()
    expect(invokes(next)).toHaveLength(1)
    expect(handler).not.toHaveBeenCalled()
  })

  it('goes to the engine once the function was unregistered', async () => {
    const { sdk, ref, next, handler } = await reconnected()
    void sdk.call({ function_id: 'math::double', payload: { n: 21 } }).catch(() => undefined)
    ref.unregister()
    await settle()
    expect(invokes(next)).toHaveLength(1)
    expect(handler).not.toHaveBeenCalled()
  })

  it('runs in-process when the connection is gone before it answered', async () => {
    const { sdk, next } = await reconnected()
    const call = sdk.call({ function_id: 'math::double', payload: { n: 21 } })
    await settle()
    next.drop()
    await expect(call).resolves.toBe(42)
  })

  it.each([
    ['the worker shuts down', 'iii is shutting down', () => sdk?.shutdown()],
    [
      'the engine rejects the worker for good',
      'WORKER_NAMESPACE_CONFLICT',
      (next: ReturnType<typeof fake.lastSocket>) =>
        next.deliver({
          type: 'registrationrejected',
          code: 'WORKER_NAMESPACE_CONFLICT',
          namespace: 'default',
          worker_name: 'billing',
          owner_worker_id: 'other',
        }),
    ],
  ])('fails and runs nowhere when %s', async (_name, message, stop) => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const { sdk, next, handler } = await reconnected()
    const call = expect(sdk.call({ function_id: 'math::double', payload: { n: 21 } })).rejects.toThrow(message)
    await settle()
    await stop(next)
    await call
    expect(handler).not.toHaveBeenCalled()
    expect(invokes(next)).toHaveLength(0)
  })

  it('does not run any more when the worker shuts down right after the connection confirmed it', async () => {
    const { sdk, next, handler } = await reconnected()
    const call = expect(sdk.call({ function_id: 'math::double', payload: { n: 21 } })).rejects.toThrow(
      'iii is shutting down',
    )
    await settle()
    next.deliver(functionRegistered('math::double'))
    // Between the decision and the call that follows it.
    await Promise.resolve()
    const stopped = sdk.shutdown()
    await call
    await stopped
    expect(handler).not.toHaveBeenCalled()
  })

  it('goes to the engine when it stays silent for 5 s, and so do the calls after it', async () => {
    const { sdk, next, handler } = await reconnected()
    const call = () => sdk.call({ function_id: 'math::double', payload: { n: 21 }, timeoutMs: 60_000 })
    void call().catch(() => undefined)
    await fake.elapse(4_900)
    expect(invokes(next)).toHaveLength(0)
    await fake.elapse(200)
    expect(invokes(next)).toHaveLength(1)
    void call().catch(() => undefined)
    expect(invokes(next)).toHaveLength(2) // at once
    expect(handler).not.toHaveBeenCalled()
    // A late confirmation counts.
    next.deliver(functionRegistered('math::double'))
    await expect(call()).resolves.toBe(42)
  })

  it('a call waits for half its timeout at most, and decides for itself alone', async () => {
    const { sdk, next } = await reconnected()
    const short = expect(
      sdk.call({ function_id: 'math::double', payload: { n: 1 }, timeoutMs: 100 }),
    ).rejects.toMatchObject({ code: 'TIMEOUT' })
    const long = sdk.call({ function_id: 'math::double', payload: { n: 21 } })
    await fake.elapse(60)
    expect(invokes(next).map((f) => f.data)).toEqual([{ n: 1 }])
    await fake.elapse(50)
    await short
    next.deliver(functionRegistered('math::double'))
    await expect(long).resolves.toBe(42)
    expect(invokes(next)).toHaveLength(1)
  })

  it('a call whose timeout passed while it waited is not made', async () => {
    const { sdk, next, handler } = await reconnected()
    const call = expect(
      sdk.call({ function_id: 'math::double', payload: { n: 21 }, timeoutMs: 100 }),
    ).rejects.toMatchObject({ code: 'TIMEOUT', message: expect.stringContaining('100ms') })
    await settle()
    // The event loop was busy: its timer is due long before it runs.
    vi.advanceTimersByTime(200)
    await call
    expect(handler).not.toHaveBeenCalled()
    expect(invokes(next)).toHaveLength(0)

    // A void call has no timeout to miss, and stays the one that was made.
    const request = { function_id: 'math::double', payload: { n: 21 }, timeoutMs: 100, action: CallAction.Void() }
    await sdk.call(request)
    ;(request.action as { type: string }).type = 'enqueue'
    vi.advanceTimersByTime(200)
    await settle()
    expect(invokes(next)).toMatchObject([{ function_id: 'math::double', action: { type: 'void' } }])
  })

  it('a call of a private function waits with the request as it was, its payload by reference', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    const seen: unknown[] = []
    for (const id of ['own::a', 'own::b']) {
      sdk.registerFunction(id, async (input: unknown) => void seen.push([id, input]), { private: true })
    }
    const confirm = (to: typeof socket) => {
      for (const id of ['own::a', 'own::b']) to.deliver(functionRegistered(id))
    }
    socket.open()
    confirm(socket)
    socket.drop()
    await fake.elapse(20)
    const next = fake.lastSocket()
    next.open()
    const payload = { n: 1 }
    const request = { function_id: 'own::a', payload, action: CallAction.Void() }
    await sdk.call(request)
    request.function_id = 'own::b'
    confirm(next)
    await settle()
    expect(seen).toHaveLength(1)
    const [id, input] = seen[0] as [string, unknown]
    expect(id).toBe('own::a')
    expect(input).toBe(payload)
  })

  it('a call with a stream goes to the engine at once', async () => {
    const { sdk, next, handler } = await reconnected()
    const { InputStream } = await import('../src/index')
    const body = InputStream.from(new Uint8Array([1, 2, 3]))
    void sdk.call({ function_id: 'math::double', payload: { body } }).catch(() => undefined)
    await settle()
    // Its pipe is made on the engine first; the call follows.
    expect(invokes(next).map((f) => f.function_id)).toEqual(['engine::channels::create'])
    expect(handler).not.toHaveBeenCalled()
  })

  it('a void call returns at once and waits in the background', async () => {
    const { sdk, next, handler } = await reconnected()
    const payload = { n: 21 }
    await expect(sdk.call({ function_id: 'math::double', payload, action: CallAction.Void() })).resolves.toBeUndefined()
    payload.n = 0
    expect(handler).not.toHaveBeenCalled()
    next.deliver(functionRegistered('math::double'))
    await settle()
    expect(handler).toHaveBeenCalledTimes(1)
    expect(handler.mock.calls[0]?.[0]).toEqual({ n: 21 })
    expect(invokes(next)).toHaveLength(0)
  })

  it('keeps its caller while it waits', async () => {
    const { sdk, next } = await reconnected()
    sdk.registerFunction('math::outer', () => sdk.call({ function_id: 'math::double', payload: { n: 1 } }))
    next.deliver({ type: 'invokefunction', invocation_id: 'outer-1', function_id: 'math::outer', data: {} })
    await settle()
    next.deliver(functionRegistered('math::double', [], { local_dispatch: false }))
    await settle()
    expect(invokes(next)[0]).toMatchObject({
      function_id: 'math::double',
      caller: { function_id: 'math::outer', invocation_id: 'outer-1' },
    })
  })
})

describe('value semantics, errors and timeouts: the same as the remote path', () => {
  it('a handler that mutates its input does not affect the caller, and the reverse', async () => {
    const { sdk, socket } = worker()
    const kept: { list: number[] } = { list: [1] }
    sdk.registerFunction('val::mutate', async (input: { list: number[]; at: Date }) => {
      input.list.push(99)
      expect(input.at).toBeInstanceOf(Date)
      return kept
    })
    socket.open()
    socket.deliver(functionRegistered('val::mutate'))
    const payload = { list: [1, 2], at: new Date(0) }
    const result = await sdk.call<typeof payload, { list: number[] }>({ function_id: 'val::mutate', payload })
    expect(payload.list).toEqual([1, 2])
    expect(result).toEqual({ list: [1] })
    expect(result).not.toBe(kept)
    result.list.push(7)
    expect(kept.list).toEqual([1])
  })

  it('falls back to JSON for values structuredClone cannot copy', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('val::echo', async (input: unknown) => input)
    socket.open()
    socket.deliver(functionRegistered('val::echo'))
    await expect(sdk.call({ function_id: 'val::echo', payload: { a: 1, f: () => 1 } })).resolves.toEqual({ a: 1 })
  })

  it('metadata is any JSON value, and null is no metadata: local, sent and received alike (decision 54)', async () => {
    const { sdk, socket } = worker()
    const seen: unknown[] = []
    sdk.registerFunction('val::meta', async (_input: unknown, metadata?: unknown) => {
      seen.push(metadata)
      return null
    })
    socket.open()
    socket.deliver(functionRegistered('val::meta'))
    socket.clear()
    const values = [null, ['a', 1], 'tag', 0, false, { tenant: 'acme' }]
    const absent = [undefined, ['a', 1], 'tag', 0, false, { tenant: 'acme' }]
    // local: the handler gets undefined for null, every other value as given
    for (const metadata of values) await sdk.call({ function_id: 'val::meta', payload: {}, metadata })
    expect(seen).toStrictEqual(absent)
    expect(socket.sent).toHaveLength(0)
    // routed: null is left off the frame
    for (const metadata of values) {
      await sdk.call({ function_id: 'val::meta', payload: {}, metadata, dispatch: 'remote', action: CallAction.Void() })
    }
    expect(invokes(socket).map((f) => ('metadata' in f ? f.metadata : undefined))).toStrictEqual(absent)
    // received: an invokefunction with metadata null reaches the handler as undefined
    seen.length = 0
    for (const [i, metadata] of values.entries()) {
      socket.deliver(fake.invokeFunction('val::meta', {}, { invocation_id: `in-${i}`, metadata: metadata as never }))
    }
    await settle()
    expect(seen).toStrictEqual(absent)
  })

  it('a failing handler rejects with the InvocationError the remote path gives', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('err::local', async () => {
      throw new Error('boom')
    })
    socket.open()
    socket.deliver(functionRegistered('err::local'))
    const local = await sdk.call({ function_id: 'err::local', payload: {} }).catch((e) => e)

    // the remote path: the engine forwards the handler's error body
    const remote = sdk.call({ function_id: 'err::remote', payload: {} }).catch((e) => e)
    const frame = invokes(socket).find((f) => f.function_id === 'err::remote') as Record<string, unknown>
    socket.deliver({
      type: 'invocationresult',
      invocation_id: frame.invocation_id,
      function_id: 'err::remote',
      error: { code: 'invocation_failed', message: 'boom', stacktrace: 'Error: boom\n    at x' },
    })
    const remoteError = await remote
    for (const e of [local, remoteError]) {
      expect(e).toBeInstanceOf(InvocationError)
      expect(e.code).toBe('invocation_failed')
      expect(e.message).toBe('invocation_failed: boom')
      expect(typeof e.stacktrace).toBe('string')
    }
    expect(local.function_id).toBe('err::local')
  })

  it('honours the caller timeout while the handler is still running, and survives its late result', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: (v: number) => void
    sdk.registerFunction(
      'slow::late',
      () =>
        new Promise<number>((r) => {
          release = r
        }),
    )
    socket.open()
    socket.deliver(functionRegistered('slow::late'))
    await settle()
    const call = sdk.call({ function_id: 'slow::late', payload: {}, timeoutMs: 50 })
    const outcome = call.catch((e) => e)
    await fake.elapse(50)
    expect(await outcome).toMatchObject({ code: 'TIMEOUT', function_id: 'slow::late' })
    release(1) // the handler finishes after the caller gave up: nothing breaks
    await settle()
  })

  it('times out like the remote path', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('slow::fn', () => new Promise(() => undefined))
    socket.open()
    socket.deliver(functionRegistered('slow::fn'))
    await expect(sdk.call({ function_id: 'slow::fn', payload: {}, timeoutMs: 30 })).rejects.toMatchObject({
      code: 'TIMEOUT',
      message: 'TIMEOUT: invocation timed out after 30ms',
      function_id: 'slow::fn',
    })
  })
})

describe('the invocation context and caller propagation', () => {
  it('currentInvocation() in a local handler, and the caller chain of nested local calls', async () => {
    const { sdk, socket } = worker()
    const seen: Record<string, InvocationContext | undefined> = {}
    sdk.registerFunction('chain::outer', async () => {
      seen.outer = sdk.currentInvocation()
      return sdk.call({ function_id: 'chain::inner', payload: {} })
    })
    sdk.registerFunction('chain::inner', async () => {
      seen.inner = sdk.currentInvocation()
      return 'done'
    })
    socket.open()
    socket.deliver(functionRegistered('chain::outer'))
    socket.deliver(functionRegistered('chain::inner'))
    expect(sdk.currentInvocation()).toBeUndefined()
    await sdk.call({ function_id: 'chain::outer', payload: {} })
    expect(seen.outer).toEqual({
      function_id: 'chain::outer',
      invocation_id: expect.any(String),
      caller: { worker_id: 'worker-1', worker_name: 'billing', namespace: 'default' },
      observe_depth: 0,
    })
    expect(seen.inner).toEqual({
      function_id: 'chain::inner',
      invocation_id: expect.any(String),
      caller: {
        worker_id: 'worker-1',
        worker_name: 'billing',
        namespace: 'default',
        function_id: 'chain::outer',
        invocation_id: seen.outer?.invocation_id,
        parent: { worker_id: 'worker-1', worker_name: 'billing', namespace: 'default' },
      },
      observe_depth: 0,
    })
  })

  it('an inbound activation sets the context, is answered, and calls made from it carry caller and observe_depth', async () => {
    const { sdk, socket } = worker()
    let seen: InvocationContext | undefined
    sdk.registerFunction('alerts::notify', async () => {
      seen = sdk.currentInvocation()
      void sdk.call({ function_id: 'mail::send', payload: {}, timeoutMs: 20 }).catch(() => undefined)
      return null
    })
    socket.open()
    socket.clear()
    socket.deliver({
      type: 'invokefunction',
      invocation_id: 'act-inv-1',
      function_id: 'alerts::notify',
      data: {},
      caller: { worker_name: 'iii-engine', function_id: 'payments::charge', invocation_id: 'inv-1' },
      observe_depth: 2,
      activation: { observer_id: 'obs-1', activation_id: 'act-1' },
    })
    await settle()
    expect(seen).toEqual({
      function_id: 'alerts::notify',
      invocation_id: 'act-inv-1',
      caller: { worker_name: 'iii-engine', function_id: 'payments::charge', invocation_id: 'inv-1' },
      activation: { observer_id: 'obs-1', activation_id: 'act-1' },
      observe_depth: 2,
    })
    const out = invokes(socket).find((f) => f.function_id === 'mail::send')
    expect(out?.caller).toEqual({
      function_id: 'alerts::notify',
      invocation_id: seen?.invocation_id,
      parent: { worker_name: 'iii-engine', function_id: 'payments::charge', invocation_id: 'inv-1' },
    })
    expect(out?.observe_depth).toBe(2)
    // an activation is answered like any call: the engine frees its in-flight slot on the reply
    expect(socket.framesOf('invocationresult')).toMatchObject([{ invocation_id: 'act-inv-1', result: null }])
  })

  it('omits observe_depth when 0, and caller outside any handler', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('a::b', async () => {
      void sdk.call({ function_id: 'x::inner', payload: {}, timeoutMs: 20 }).catch(() => undefined)
      return null
    })
    socket.open()
    socket.deliver({ type: 'invokefunction', invocation_id: 'i-1', function_id: 'a::b', data: {} })
    await settle()
    void sdk.call({ function_id: 'x::outer', payload: {}, timeoutMs: 20 }).catch(() => undefined)
    const inner = invokes(socket).find((f) => f.function_id === 'x::inner')
    const outer = invokes(socket).find((f) => f.function_id === 'x::outer')
    expect(inner?.caller).toEqual({ function_id: 'a::b', invocation_id: 'i-1' })
    expect(inner).not.toHaveProperty('observe_depth')
    expect(outer).not.toHaveProperty('caller')
  })

  it('sends no caller to an engine without observe.v1', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('a::b', async () => {
      void sdk.call({ function_id: 'x::inner', payload: {}, timeoutMs: 20 }).catch(() => undefined)
      return null
    })
    socket.open('legacy')
    socket.deliver({ type: 'invokefunction', invocation_id: 'i-1', function_id: 'a::b', data: {} })
    await settle()
    const inner = invokes(socket).find((f) => f.function_id === 'x::inner')
    expect(inner).toBeDefined()
    expect(inner).not.toHaveProperty('caller')
  })
})

describe("iii's delivery: local calls are evaluated and reported (v2 §4.4)", () => {
  async function observed(observers: Record<string, unknown>[], reporter?: object) {
    fake.fakeClock()
    const { sdk, socket } = worker({ reporter })
    sdk.registerFunction('payments::charge', async (input: { amount: number; fail?: boolean }) => {
      if (input.fail) throw new Error('card declined')
      ;(input as Record<string, unknown>).mutated = true
      return { charged: input.amount }
    })
    socket.open()
    socket.deliver(functionRegistered('payments::charge', observers))
    await settle()
    socket.clear()
    return { sdk, socket }
  }

  it('reports a matched call once, with the union of the matched observers captures', async () => {
    const { sdk, socket } = await observed([
      observerInfo('big', 'alerts::big', {
        filters: { $and: [{ 'input.amount': { $gte: 500 } }] },
        capture: ['input'],
      }),
      observerInfo('out', 'audit::out', {
        filters: { $and: [{ 'output.charged': { $gt: 0 } }] },
        capture: ['output'],
      }),
      observerInfo('errors', 'alerts::err', { capture: ['error'] }),
    ])
    await sdk.call({ function_id: 'payments::charge', payload: { amount: 750 }, metadata: { tenant: 'acme' } })
    await sdk.call({ function_id: 'payments::charge', payload: { amount: 0 } })
    await fake.elapse(10)
    const items = reportedItems(socket)
    expect(items).toHaveLength(1)
    expect(items[0]).toEqual({
      function_id: 'payments::charge',
      namespace: 'default',
      invocation_id: expect.any(String),
      matched: ['big', 'out'],
      status: 'success',
      input: { amount: 750 }, // as the caller passed it, not as the handler left it
      output: { charged: 750 },
      started_at_ms: expect.any(Number),
      duration_ms: expect.any(Number),
      observe_depth: 0,
    })
  })

  it('capture decides the outcomes: error without input or output sees only failures; [] only successes', async () => {
    const { sdk, socket } = await observed([
      observerInfo('errors', 'alerts::err', { capture: ['error', 'caller'] }),
      observerInfo('all', 'audit::all', { capture: ['input', 'error'] }),
      observerInfo('empty', 'audit::count', { capture: [] }),
    ])
    await sdk.call({ function_id: 'payments::charge', payload: { amount: 1, fail: true } }).catch(() => undefined)
    await sdk.call({ function_id: 'payments::charge', payload: { amount: 2 } })
    await fake.elapse(10)
    const items = reportedItems(socket)
    expect(items.map((i) => i.matched)).toEqual([
      ['errors', 'all'],
      ['all', 'empty'],
    ])
    expect(items[0]).toMatchObject({
      status: 'error',
      input: { amount: 1, fail: true },
      error: { code: 'invocation_failed', message: 'card declined' },
    })
    // made outside any handler: no caller (the engine stamps the worker)
    expect(items[0]).not.toHaveProperty('caller')
    expect(items[1]).toMatchObject({ status: 'success', input: { amount: 2 } })
    expect(items[1]).not.toHaveProperty('output')
  })

  it('the caller of a call made inside a handler: that invocation, never worker_id / worker_name / namespace / context', async () => {
    const { sdk, socket } = await observed([observerInfo('all', 'audit::all', { capture: ['input', 'caller'] })])
    let caller: unknown
    sdk.registerFunction('checkout::confirm', async () => {
      caller = sdk.currentInvocation()?.caller
      return sdk.call({ function_id: 'payments::charge', payload: { amount: 5 } })
    })
    socket.deliver(functionRegistered('checkout::confirm'))
    await settle()
    socket.deliver({
      type: 'invokefunction',
      invocation_id: 'inv-confirm',
      function_id: 'checkout::confirm',
      data: {},
      caller: {
        worker_id: 'w-web',
        worker_name: 'web',
        namespace: 'edge',
        context: { session_id: 's-1' },
        function_id: 'web::submit',
        invocation_id: 'inv-web',
      },
    })
    await settle()
    expect(caller).toMatchObject({ worker_name: 'web', context: { session_id: 's-1' } })
    await fake.elapse(10)
    expect(reportedItems(socket).map((i) => i.caller)).toEqual([
      {
        function_id: 'checkout::confirm',
        invocation_id: 'inv-confirm',
        parent: {
          worker_id: 'w-web',
          worker_name: 'web',
          namespace: 'edge',
          function_id: 'web::submit',
          invocation_id: 'inv-web',
        },
      },
    ])
  })

  it('reports nothing for a call no filter matches, and nothing at all for an unobserved function', async () => {
    const { sdk, socket } = await observed([
      observerInfo('big', 'alerts::big', { filters: { $and: [{ 'input.amount': { $gte: 500 } }] } }),
    ])
    for (let i = 0; i < 100; i++) await sdk.call({ function_id: 'payments::charge', payload: { amount: i } })
    await fake.elapse(10)
    expect(socket.sent).toHaveLength(0)
  })

  it('reports the input and metadata as they were when the call started', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: () => void
    sdk.registerFunction('snap::fn', async (input: { n: number }) => {
      await new Promise<void>((r) => {
        release = r
      })
      return input.n
    })
    socket.open()
    socket.deliver(
      functionRegistered('snap::fn', [observerInfo('o', 'audit::snap', { capture: ['input', 'metadata'] })]),
    )
    await settle()
    socket.clear()
    const payload = { n: 1 }
    const metadata = { tenant: 'acme' }
    const call = sdk.call({ function_id: 'snap::fn', payload, metadata })
    await settle()
    payload.n = 99 // the caller changes its objects while the call runs
    metadata.tenant = 'other'
    release()
    await call
    await fake.elapse(10)
    expect(reportedItems(socket).map((i) => [i.input, i.metadata])).toEqual([[{ n: 1 }, { tenant: 'acme' }]])
  })

  it('evaluates a call against the observers active when it started', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: () => void
    sdk.registerFunction('slow::op', async (n: number) => {
      if (n === 1) {
        await new Promise<void>((r) => {
          release = r
        })
      }
      return n
    })
    socket.open()
    socket.deliver(functionRegistered('slow::op', [], { revision: 1 }))
    await settle()
    socket.clear()
    const first = sdk.call({ function_id: 'slow::op', payload: 1 }) // starts unobserved
    await settle()
    socket.deliver(fake.observerAdded('slow::op', 2, observerInfo('late', 'audit::late', { capture: ['input'] })))
    await settle()
    release()
    await first
    await sdk.call({ function_id: 'slow::op', payload: 2 })
    await fake.elapse(10)
    expect(reportedItems(socket).map((i) => i.input)).toEqual([2])
  })

  it(
    'zero-wire: 1 000 000 local calls of an unobserved function send no per-call frame',
    { timeout: 120_000 },
    async () => {
      // On a fake clock, so the 10 s localinvocationstats timer cannot fire
      // however long the loop takes; that frame counts calls, it is not per call.
      fake.fakeClock()
      const { sdk, socket } = worker()
      sdk.registerFunction('hot::path', async (n: number) => n + 1)
      socket.open()
      socket.deliver(functionRegistered('hot::path'))
      await settle()
      socket.clear()
      for (let i = 0; i < 1_000_000; i++) await sdk.call({ function_id: 'hot::path', payload: i })
      await fake.elapse(10)
      expect(socket.frames().filter((f) => f.type !== 'localinvocationstats')).toEqual([])
      await fake.elapse(10_000)
      expect(socket.framesOf('localinvocationstats')).toMatchObject([
        { functions: [{ function_id: 'hot::path', count: 1_000_000, errors: 0 }] },
      ])
      // Positive control, same harness and counter: once observed, the same calls reach the wire.
      socket.deliver(fake.observerAdded('hot::path', 1, observerInfo('watch', 'audit::hot', { capture: ['input'] })))
      await settle()
      socket.clear()
      for (let i = 0; i < 10; i++) await sdk.call({ function_id: 'hot::path', payload: i })
      await fake.elapse(10)
      expect(socket.framesOf('invocationsobserved').length).toBeGreaterThan(0)
      expect(reportedItems(socket)).toHaveLength(10)
    },
  )

  it('counts local invocations in localinvocationstats, only when non-zero', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('math::inc', async (n: number) => {
      if (n < 0) throw new Error('negative')
      return n + 1
    })
    socket.open()
    socket.deliver(functionRegistered('math::inc'))
    socket.clear()
    await fake.elapse(20_000)
    expect(socket.framesOf('localinvocationstats')).toHaveLength(0)
    await sdk.call({ function_id: 'math::inc', payload: 1 })
    await sdk.call({ function_id: 'math::inc', payload: -1 }).catch(() => undefined)
    await fake.elapse(10_000)
    const stats = socket.framesOf('localinvocationstats')
    expect(stats).toHaveLength(1)
    expect(stats[0]).toMatchObject({
      functions: [{ function_id: 'math::inc', count: 2, errors: 1, duration_ms_sum: expect.any(Number) }],
      dropped_reports: [],
    })
  })
})

describe('the reporter against the socket and the function registry', () => {
  const statsDrops = (socket: ReturnType<typeof fake.lastSocket>) =>
    socket.framesOf('localinvocationstats').flatMap((f) => f.dropped_reports as Record<string, unknown>[])

  it('a peer that stops reading cannot grow memory: unwritten bytes count against the bound', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker({ reporter: { maxBytes: 64 * 1024 } })
    sdk.registerFunction('big::fn', async (input: { blob: string }) => input.blob.length)
    socket.open()
    socket.deliver(functionRegistered('big::fn', [observerInfo('o', 'audit::big', { capture: ['input'] })]))
    await settle()
    // ws keeps what it cannot write: bufferedAmount only grows
    const send = socket.send.bind(socket)
    socket.send = (data, callback) => {
      socket.bufferedAmount += Buffer.byteLength(String(data))
      send(data, callback)
    }
    socket.clear()
    const blob = 'z'.repeat(2048)
    for (let i = 0; i < 500; i++) {
      await sdk.call({ function_id: 'big::fn', payload: { blob, i } })
      if (i % 50 === 0) await fake.elapse(10)
    }
    await fake.elapse(500)
    const handedOver = socket.framesOf('invocationsobserved').reduce((n, f) => n + JSON.stringify(f).length, 0)
    expect(handedOver).toBeGreaterThan(0)
    expect(handedOver).toBeLessThan(64 * 1024 + 70 * 1024) // the bound plus at most one frame in flight
    await fake.elapse(10_000)
    expect(statsDrops(socket)).toEqual([expect.objectContaining({ function_id: 'big::fn', reason: 'BUFFER_FULL' })])
  })

  it('FUNCTION_NAMESPACE_CONFLICT and unregister() discard the function’s held reports as INACTIVE; others still go out', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    const fns: Record<string, FunctionRef> = {}
    for (const id of ['f::one', 'f::two', 'f::three']) {
      fns[id] = sdk.registerFunction(id, async (n: number) => n)
    }
    socket.open()
    for (const id of Object.keys(fns)) {
      socket.deliver(functionRegistered(id, [observerInfo(`o-${id}`, 'audit::any', { capture: ['input'] })]))
    }
    await settle()
    socket.drop() // reports are held while disconnected
    for (const id of Object.keys(fns)) {
      for (let i = 0; i < 3; i++) await sdk.call({ function_id: id, payload: i })
    }
    const reporter = (sdk as unknown as { reporter: { size: number; drops: Map<string, Map<string, number>> } })
      .reporter
    expect(reporter.size).toBe(9)
    fns['f::three'].unregister() // discarded now, not at the next flush
    expect(reporter.size).toBe(6)
    expect(reporter.drops.get('f::three')?.get('INACTIVE')).toBe(3)
    await fake.elapse(1500)
    const next = fake.lastSocket()
    next.open()
    next.deliver({
      type: 'registrationrejected',
      code: 'FUNCTION_NAMESPACE_CONFLICT',
      namespace: 'default',
      function_id: 'f::one',
      owner_worker_id: 'other',
    })
    next.deliver(functionRegistered('f::two', [observerInfo('o-f::two', 'audit::any', { capture: ['input'] })]))
    await settle()
    await fake.elapse(10)
    expect(reportedItems(next).map((i) => [i.function_id, i.input])).toEqual([
      ['f::two', 0],
      ['f::two', 1],
      ['f::two', 2],
    ])
    await fake.elapse(10_000)
    expect(statsDrops(next)).toEqual([
      { function_id: 'f::three', reason: 'INACTIVE', count: 3 },
      { function_id: 'f::one', reason: 'INACTIVE', count: 3 },
    ])
  })

  it('a local call already running when the function is refused never leaves a held report', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: () => void
    sdk.registerFunction('f::slow', async (n: number) => {
      await new Promise<void>((r) => {
        release = r
      })
      return n
    })
    socket.open()
    socket.deliver(functionRegistered('f::slow', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    const call = sdk.call({ function_id: 'f::slow', payload: 1 }) // evaluated against the set at start
    await settle()
    socket.deliver({
      type: 'registrationrejected',
      code: 'FUNCTION_NAMESPACE_CONFLICT',
      namespace: 'default',
      function_id: 'f::slow',
      owner_worker_id: 'other',
    })
    await settle()
    release()
    await expect(call).resolves.toBe(1)
    const reporter = (sdk as unknown as { reporter: { size: number; drops: Map<string, Map<string, number>> } })
      .reporter
    await fake.elapse(10) // the flush: still refused, so gone
    expect(reporter.size).toBe(0)
    expect(reporter.drops.get('f::slow')?.get('INACTIVE')).toBe(1)
    expect(reportedItems(socket)).toEqual([])
  })

  const conflict = (fn: string) => ({
    type: 'registrationrejected',
    code: 'FUNCTION_NAMESPACE_CONFLICT',
    namespace: 'default',
    function_id: fn,
    owner_worker_id: 'other',
  })

  it('a refused function confirmed again on a reconnect reports its later local calls', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('f::back', async (n: number) => n)
    socket.open()
    socket.deliver(functionRegistered('f::back', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    socket.deliver(conflict('f::back'))
    await settle()
    socket.drop()
    await fake.elapse(1500)
    const next = fake.lastSocket()
    next.open() // the other owner left: the replayed registration is accepted
    next.deliver(functionRegistered('f::back', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    await sdk.call({ function_id: 'f::back', payload: 7 })
    await fake.elapse(10)
    expect(reportedItems(next).map((i) => i.input)).toEqual([7])
  })

  it('a function refused and then confirmed on the same connection reports again (functionregistered clears the refusal)', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('f::same', async (n: number) => n)
    socket.open()
    socket.deliver(functionRegistered('f::same', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    socket.deliver(conflict('f::same'))
    await settle()
    socket.deliver(functionRegistered('f::same', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    await sdk.call({ function_id: 'f::same', payload: 3 })
    await fake.elapse(10)
    expect(reportedItems(socket).map((i) => i.input)).toEqual([3])
  })

  it('a call running across conflict → disconnect → re-confirmation is reported, not dropped', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: () => void
    sdk.registerFunction('f::span', async (n: number) => {
      await new Promise<void>((r) => {
        release = r
      })
      return n
    })
    socket.open()
    socket.deliver(functionRegistered('f::span', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    const call = sdk.call({ function_id: 'f::span', payload: 1 })
    await settle()
    socket.deliver(conflict('f::span'))
    await settle()
    socket.drop()
    release()
    await expect(call).resolves.toBe(1) // completes while disconnected: held, not dropped
    await fake.elapse(1500)
    const next = fake.lastSocket()
    next.open()
    next.deliver(functionRegistered('f::span', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    await fake.elapse(10)
    expect(reportedItems(next).map((i) => [i.input, i.matched])).toEqual([[1, ['o']]])
  })

  it('a call running across unregister + register of the same id is reported for the new registration', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: () => void
    const handler = async (n: number) => {
      await new Promise<void>((r) => {
        release = r
      })
      return n
    }
    const first = sdk.registerFunction('f::again', handler)
    socket.open()
    socket.deliver(functionRegistered('f::again', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    const call = sdk.call({ function_id: 'f::again', payload: 2 })
    await settle()
    first.unregister()
    sdk.registerFunction('f::again', async (n: number) => n)
    socket.deliver(functionRegistered('f::again', [observerInfo('o', 'audit::any', { capture: ['input'] })]))
    await settle()
    release()
    await expect(call).resolves.toBe(2)
    await fake.elapse(10)
    expect(reportedItems(socket).map((i) => [i.input, i.matched])).toEqual([[2, ['o']]])
  })

  it('held reports of a function are neither expired nor discarded while its hooks run after a reconnect', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: () => void
    sdk
      .registerFunction('f::hooked', async (n: number) => n)
      .onObserverAdded(async (obs) => {
        if (obs.id === 'slow') {
          await new Promise<void>((r) => {
            release = r
          })
        }
      })
    socket.open()
    socket.deliver(functionRegistered('f::hooked', [observerInfo('a', 'audit::a', { capture: ['input'] })]))
    await settle()
    socket.drop()
    for (let i = 0; i < 3; i++) await sdk.call({ function_id: 'f::hooked', payload: i }) // held: disconnected
    await fake.elapse(1500)
    const next = fake.lastSocket()
    next.open()
    next.deliver(
      functionRegistered('f::hooked', [
        observerInfo('a', 'audit::a', { capture: ['input'] }),
        observerInfo('slow', 'audit::slow', { capture: ['input'] }),
      ]),
    )
    await settle()
    await fake.elapse(25_000) // the slow hook is still running (its timeout is 30 s)
    expect(reportedItems(next)).toEqual([])
    const reporter = (sdk as unknown as { reporter: { size: number } }).reporter
    expect(reporter.size).toBe(3)
    release()
    await settle()
    await fake.elapse(10)
    expect(reportedItems(next).map((i) => [i.input, i.matched])).toEqual([
      [0, ['a']],
      [1, ['a']],
      [2, ['a']],
    ])
  })
})

describe('when a hosted observer fires: the view `fires_on`, else the legacy `on` (decision 61)', () => {
  const legacyWarnings = () =>
    vi
      .mocked(console.warn)
      .mock.calls.filter(([message]) => String(message).includes('does not support observe.capture'))

  async function hosted(features: readonly string[], observers: Record<string, unknown>[]) {
    fake.fakeClock()
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const { sdk, socket } = worker()
    sdk.registerFunction('payments::charge', async (input: { fail?: boolean }) => {
      if (input.fail) throw new Error('card declined')
      return { charged: true }
    })
    socket.open([...features])
    socket.deliver(functionRegistered('payments::charge', observers))
    await settle()
    socket.clear()
    return { sdk, socket }
  }

  /** One failed call, then one that succeeds: the observers each one matched. */
  async function outcomes(sdk: IIIClient, socket: ReturnType<typeof fake.lastSocket>) {
    await sdk.call({ function_id: 'payments::charge', payload: { fail: true } }).catch(() => undefined)
    await sdk.call({ function_id: 'payments::charge', payload: {} })
    await fake.elapse(10)
    const items = reportedItems(socket)
    socket.clear()
    return items.map((i) => [i.status, i.matched])
  }

  it('an engine with observe.capture: fires as the view says, whatever capture says, and no warning', async () => {
    const { sdk, socket } = await hosted(fake.ENGINE_FEATURES, [
      observerInfo('err-by-fires', 'audit::a', { capture: ['input'], fires_on: ['error'] }),
      observerInfo('ok-by-fires', 'audit::b', { capture: ['error'], fires_on: ['success'] }),
      observerInfo('both', 'audit::c', { capture: ['caller'], fires_on: ['success', 'error'] }),
    ])
    expect(await outcomes(sdk, socket)).toEqual([
      ['error', ['err-by-fires', 'both']],
      ['success', ['ok-by-fires', 'both']],
    ])
    expect(legacyWarnings()).toHaveLength(0)
  })

  it.each([
    ['a 0.25 engine', fake.ENGINE_FEATURES_V1],
    ['an rc engine', fake.ENGINE_FEATURES_RC],
  ] as const)('%s (no fires_on): on absent => success only, error, complete, whatever capture says; one warning', async (_name, features) => {
    const { sdk, socket } = await hosted(features, [
      // capture alone would fire this one on errors only
      observerInfo('absent', 'audit::a', { capture: ['error'], fires_on: null }),
      observerInfo('error', 'audit::b', { capture: ['input', 'output'], fires_on: null, on: 'error' }),
      observerInfo('complete', 'audit::c', { capture: ['input'], fires_on: null, on: 'complete' }),
      observerInfo('success', 'audit::d', { capture: ['error'], fires_on: null, on: 'success' }),
    ])
    expect(await outcomes(sdk, socket)).toEqual([
      ['error', ['error', 'complete']],
      ['success', ['absent', 'complete', 'success']],
    ])
    // another legacy view later: still one warning per client
    socket.deliver(
      fake.observerAdded('payments::charge', 1, observerInfo('late', 'audit::e', { fires_on: null, on: 'error' })),
    )
    await settle()
    expect(legacyWarnings()).toHaveLength(1)
    expect(String(legacyWarnings()[0][0])).toMatch(/deprecated.*future version.*upgrade the engine/)
  })

  it('a view with fires_on wins over a legacy on in the same view', async () => {
    const { sdk, socket } = await hosted(fake.ENGINE_FEATURES, [
      observerInfo('o', 'audit::a', { capture: ['input'], fires_on: ['success'], on: 'error' }),
    ])
    expect(await outcomes(sdk, socket)).toEqual([['success', ['o']]])
    expect(legacyWarnings()).toHaveLength(0)
  })

  it('an array under `fires` (the activation count elsewhere) is never read as the outcomes', async () => {
    const { sdk, socket } = await hosted(fake.ENGINE_FEATURES_RC, [
      { ...observerInfo('o', 'audit::a', { capture: ['input'], fires_on: null }), fires: ['error'] },
    ])
    expect(await outcomes(sdk, socket)).toEqual([['success', ['o']]])
    expect(legacyWarnings()).toHaveLength(1)
  })

  it('the hot path reads the bits computed when the observer was announced, not its capture', async () => {
    let held: Record<string, unknown> | undefined
    fake.fakeClock()
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const { sdk, socket } = worker()
    sdk
      .registerFunction('payments::charge', async (input: { fail?: boolean }) => {
        if (input.fail) throw new Error('card declined')
        return { charged: true }
      })
      .onObserverAdded((obs) => {
        held = obs as unknown as Record<string, unknown>
      })
    socket.open()
    socket.deliver(
      functionRegistered('payments::charge', [
        observerInfo('o', 'audit::a', { capture: ['input'], fires_on: ['success'] }),
      ]),
    )
    await settle()
    expect(held).toMatchObject({ firesOnSuccess: true, firesOnError: false })
    // capture changed behind the SDK's back: firing does not follow it
    ;(held as { capture: string[] }).capture = ['error']
    socket.clear()
    expect(await outcomes(sdk, socket)).toEqual([['success', ['o']]])
    const observer = held as unknown as { matches(call: Record<string, unknown>): boolean }
    expect(observer.matches({ status: 'success' })).toBe(true)
    expect(observer.matches({ status: 'error' })).toBe(false)

    // a new view of the same observer recomputes them (functionregistered after a reconnect, same args)
    socket.deliver(
      functionRegistered(
        'payments::charge',
        [observerInfo('o', 'audit::a', { capture: ['input'], fires_on: ['error'] })],
        { revision: 5 },
      ),
    )
    await settle()
    expect(held).toMatchObject({ firesOnSuccess: false, firesOnError: true })
    socket.clear()
    expect(await outcomes(sdk, socket)).toEqual([['error', ['o']]])
  })
})

describe('a handler that returns its input (output_is_input, decision 4)', () => {
  it('a private event source reports its input once, with output_is_input', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('cron::on-tick', (tick: { n: number }) => tick, { private: true })
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('o', 'audit::tick')]))
    await settle()
    socket.clear()
    await sdk.call({ function_id: 'cron::on-tick', payload: { n: 1 } })
    await fake.elapse(10)
    const [item] = reportedItems(socket)
    expect(item).toMatchObject({ input: { n: 1 }, output_is_input: true })
    expect(item).not.toHaveProperty('output')
  })

  it.each([
    ['the engine has no observe.v2', fake.ENGINE_FEATURES_V1, ['input', 'output']],
    ['the observers do not capture the input', fake.ENGINE_FEATURES, ['output']],
  ] as const)('carries output when %s', async (_name, features, capture) => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    // A primitive is its own copy: the handler returns the value the delivery sees.
    sdk.registerFunction('math::same', (n: number) => n)
    socket.open([...features])
    socket.deliver(functionRegistered('math::same', [observerInfo('o', 'audit::same', { capture: [...capture] })]))
    await settle()
    socket.clear()
    await sdk.call({ function_id: 'math::same', payload: 2 })
    await fake.elapse(10)
    const [item] = reportedItems(socket)
    expect(item.output).toBe(2)
    expect(item).not.toHaveProperty('output_is_input')
  })

  it('a non-private handler that returns its own input unchanged reports it once, with output_is_input', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('echo::fn', (input: { n: number; tags: string[] }) => input)
    socket.open()
    socket.deliver(functionRegistered('echo::fn', [observerInfo('o', 'audit::echo')]))
    await settle()
    socket.clear()
    const payload = { n: 3, tags: ['a'] }
    const out = await sdk.call<typeof payload, typeof payload>({ function_id: 'echo::fn', payload })
    expect(out).toEqual(payload)
    expect(out).not.toBe(payload)
    await fake.elapse(10)
    const [item] = reportedItems(socket)
    expect(item).toMatchObject({ input: { n: 3, tags: ['a'] }, output_is_input: true })
    expect(item).not.toHaveProperty('output')
  })

  it.each([
    [
      'changes its input before returning it',
      (input: { n: number }) => {
        input.n += 1
        return input
      },
      { n: 4 },
    ],
    ['returns an equal object of its own', (input: { n: number }) => ({ ...input }), { n: 3 }],
  ] as const)('a non-private handler that %s reports both: the input as the call started', async (_name, handler, output) => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('echo::fn', handler)
    socket.open()
    socket.deliver(functionRegistered('echo::fn', [observerInfo('o', 'audit::echo')]))
    await settle()
    socket.clear()
    await expect(sdk.call({ function_id: 'echo::fn', payload: { n: 3 } })).resolves.toEqual(output)
    await fake.elapse(10)
    const [item] = reportedItems(socket)
    expect(item).toMatchObject({ input: { n: 3 }, output })
    expect(item).not.toHaveProperty('output_is_input')
  })

  it('compares the two copies as JSON data in one walk; any other object, or one reached twice, counts as changed', () => {
    expect(sameData({ a: [1, { b: null }], n: Number.NaN }, { n: Number.NaN, a: [1, { b: null }] })).toBe(true)
    expect(sameData({ a: [1] }, { a: [1, 2] })).toBe(false)
    expect(sameData({ a: 1 }, { a: 1, b: undefined })).toBe(false)
    expect(sameData({ at: new Date(0) }, { at: new Date(0) })).toBe(false)
    const cycle: Record<string, unknown> = {}
    cycle.self = cycle
    const other: Record<string, unknown> = {}
    other.self = other
    expect(sameData(cycle, other)).toBe(false)
    const shared = { n: 1 }
    expect(sameData({ x: shared, y: shared }, { x: { n: 1 }, y: { n: 1 } })).toBe(false)
  })
})

describe('private functions: input and result by reference (v2 §6, decision 22)', () => {
  const env = process.env.NODE_ENV
  afterEach(() => {
    process.env.NODE_ENV = env
  })

  async function source(nodeEnv: string) {
    process.env.NODE_ENV = nodeEnv
    const { sdk, socket } = worker()
    const seen: { input?: unknown } = {}
    const result = { list: [1] }
    sdk.registerFunction(
      'cron::on-tick',
      (input: { list: number[] }) => {
        seen.input = input
        return result
      },
      { private: true },
    )
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick'))
    await settle()
    return { sdk, seen, result }
  }

  it('copies neither the input nor the result', async () => {
    const { sdk, seen, result } = await source('production')
    const payload = { list: [1, 2] }
    const out = await sdk.call({ function_id: 'cron::on-tick', payload })
    expect(seen.input).toBe(payload)
    expect(out).toBe(result)
    expect(Object.isFrozen(payload)).toBe(false)
  })

  it("freezes both when NODE_ENV is 'development', so a write throws", async () => {
    const { sdk, seen, result } = await source('development')
    const payload = { list: [1, 2], at: new Date(0) }
    const out = await sdk.call<typeof payload, { list: number[] }>({ function_id: 'cron::on-tick', payload })
    expect(seen.input).toBe(payload)
    expect(out).toBe(result)
    expect(() => payload.list.push(3)).toThrow(TypeError)
    expect(() => out.list.push(3)).toThrow(TypeError)
    // a class instance is left alone
    expect(Object.isFrozen(payload.at)).toBe(false)
  })

  it('in development the result is frozen before the hooks read it: a write from a match or deliver hook throws', async () => {
    fake.fakeClock()
    process.env.NODE_ENV = 'development'
    const { sdk, socket } = worker()
    const writes: string[] = []
    const write = (where: string, call: { output?: unknown }) => {
      try {
        ;(call.output as { m: number }).m = 0
        writes.push(`${where}: written`)
      } catch (error) {
        writes.push(`${where}: ${(error as Error).constructor.name}`)
      }
    }
    sdk
      .registerFunction('cron::on-tick', (tick: { n: number }) => ({ m: tick.n }), { private: true })
      .onObservationMatch((_obs, call) => {
        write('match', call)
        return true
      })
    sdk
      .registerFunction('http::on-request', (request: { n: number }) => ({ m: request.n }), { private: true })
      .onObservationDeliver((call) => {
        write('deliver', call)
        return call.output
      })
    socket.open()
    socket.deliver(functionRegistered('cron::on-tick', [observerInfo('o', 'audit::tick')]))
    socket.deliver(functionRegistered('http::on-request'))
    await settle()
    socket.clear()
    await expect(sdk.call({ function_id: 'cron::on-tick', payload: { n: 1 } })).resolves.toEqual({ m: 1 })
    await expect(sdk.call({ function_id: 'http::on-request', payload: { n: 2 } })).resolves.toEqual({ m: 2 })
    expect(writes).toEqual(['match: TypeError', 'deliver: TypeError'])
    await fake.elapse(10)
    // what observers receive is the handler's value
    expect(reportedItems(socket).map((i) => i.output)).toEqual([{ m: 1 }])
  })

  it('a non-private function still copies both', async () => {
    process.env.NODE_ENV = 'development'
    const { sdk, socket } = worker()
    const result = { list: [1] }
    sdk.registerFunction('val::fn', (input: { list: number[] }) => {
      input.list.push(9)
      return result
    })
    socket.open()
    socket.deliver(functionRegistered('val::fn'))
    await settle()
    const payload = { list: [1] }
    const out = await sdk.call({ function_id: 'val::fn', payload })
    expect(payload.list).toEqual([1])
    expect(out).not.toBe(result)
    expect(Object.isFrozen(out)).toBe(false)
  })
})

describe('a deliver hook on the local path', () => {
  it("the caller gets a copy of what the hook returns, and the hook sees the call's input as the caller passed it", async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    const answer = { status: 'accepted' }
    let seenInput: unknown
    sdk
      .registerFunction('orders::submit', (order: { qty: number }) => {
        order.qty = 0
        return { id: 'o-1' }
      })
      .onObservationDeliver((call) => {
        seenInput = call.input
        return answer
      })
    socket.open()
    socket.deliver(functionRegistered('orders::submit'))
    await settle()
    socket.clear()
    const out = await sdk.call({ function_id: 'orders::submit', payload: { qty: 2 } })
    expect(out).toEqual(answer)
    expect(out).not.toBe(answer)
    expect(seenInput).toEqual({ qty: 2 })
    await fake.elapse(10)
    expect(socket.sent).toHaveLength(0)
  })
})
