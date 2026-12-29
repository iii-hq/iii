import { Readable } from 'node:stream'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/index'
import type { FakeSocket, Frame } from './observe-fake-engine'

vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
// The default CI setup imports the real SDK before this suite installs its socket mock.
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { CallAction, callFunctionRef, functionRefSchema, payloadFunctionRef, registerWorker } = await import(
  '../src/index'
)

/** An engine that answers every registration by its publication. */
const PUBLICATION = [...fake.ENGINE_FEATURES, 'fx.context.v1', 'fx.function-policy.v1', 'fx.publication.v1']
const clients: IIIClient[] = []
const unhandled: unknown[] = []
const noteUnhandled = (reason: unknown) => void unhandled.push(reason)

const handler = () => null
const VOID = { action: CallAction.Void() }

function worker() {
  const sdk = registerWorker('ws://start-order.test', {
    otel: { enabled: false },
    enableMetricsReporting: false,
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
  })
  clients.push(sdk)
  return { sdk, socket: fake.lastSocket() }
}

/** The engine's hello on a socket that `open(null)` opened. */
function hello(socket: FakeSocket, features: string[] = fake.ENGINE_FEATURES, worker_id = 'worker-1') {
  socket.deliver({ type: 'workerregistered', worker_id, reattach_token: 'token-1', features })
}

const calls = (socket: FakeSocket) =>
  socket.framesOf('invokefunction').filter((f) => f.function_id !== 'engine::workers::register')

/** What the SDK sent, one word per frame: its type and what it names. */
const wire = (socket: FakeSocket) =>
  socket.frames().map((f: Frame) => `${f.type} ${f.function_id ?? f.id ?? f.previous_worker_id}`)

const HANDSHAKE = 'invokefunction engine::workers::register'

beforeEach(() => {
  unhandled.length = 0
  process.on('unhandledRejection', noteUnhandled)
})

afterEach(async () => {
  for (const sdk of clients.splice(0)) await sdk.shutdown()
  vi.restoreAllMocks()
  vi.useRealTimers()
  process.off('unhandledRejection', noteUnhandled)
})

describe('a call of an own function without a marked schema, while the worker is not connected', () => {
  it('a void call resolves at once, and no rejection follows when nobody awaits it', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('orders::created', handler)
    const done = vi.fn()
    void sdk.call({ function_id: 'orders::created', payload: 1, timeoutMs: 20, ...VOID }).then(done)
    await fake.settle()
    expect(done).toHaveBeenCalledOnce()

    await fake.elapse(1000)
    await fake.settle()
    expect(unhandled).toEqual([])

    socket.open(PUBLICATION)
    expect(wire(socket)).toEqual([HANDSHAKE, 'registerfunction orders::created', 'invokefunction orders::created'])
    expect(calls(socket)[0]).not.toHaveProperty('invocation_id')
  })

  it('has no limit on how many calls wait', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('orders::created', handler)
    const failed = vi.fn()
    for (let payload = 0; payload < 300; payload++) {
      sdk.call({ function_id: 'orders::created', payload, ...(payload % 2 ? VOID : {}) }).catch(failed)
    }
    await fake.settle()
    expect(failed).not.toHaveBeenCalled()
    socket.open(PUBLICATION)
    expect(calls(socket).map((f) => f.data)).toEqual(Array.from({ length: 300 }, (_, i) => i))
    for (const { invocation_id } of calls(socket)) {
      if (invocation_id) socket.deliver({ type: 'invocationresult', invocation_id, result: null })
    }
    await fake.settle()
    expect(failed).not.toHaveBeenCalled()
  })

  it('an enqueue goes out on reconnect without waiting for the answer to the registration', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('orders::created', handler)
    socket.open(PUBLICATION)
    socket.drop()
    const request = { function_id: 'orders::created', action: CallAction.Enqueue({ queue: 'jobs' }) }
    const queued = sdk.call({ ...request, payload: 'job' })
    // Its caller got a TIMEOUT before the connection came back.
    const late = expect(sdk.call({ ...request, payload: 'late', timeoutMs: 5 })).rejects.toMatchObject({
      code: 'TIMEOUT',
    })
    await fake.elapse(30)
    await late
    const next = fake.lastSocket()
    next.open(PUBLICATION)
    expect(calls(next).map((f) => f.data)).toEqual(['job'])
    next.deliver({
      type: 'invocationresult',
      invocation_id: calls(next)[0].invocation_id,
      result: { messageReceiptId: 'job-1' },
    })
    await expect(queued).resolves.toEqual({ messageReceiptId: 'job-1' })
  })

  it('goes to the engine after unregister(), which answers for the id', async () => {
    const { sdk, socket } = worker()
    const ref = sdk.registerFunction('orders::created', handler)
    const call = sdk.call({ function_id: 'orders::created', payload: null })
    ref.unregister()
    socket.open(PUBLICATION)
    const [sent] = calls(socket)
    expect(sent).toMatchObject({ function_id: 'orders::created' })
    socket.deliver({ type: 'invocationresult', invocation_id: sent.invocation_id, result: 'another worker' })
    await expect(call).resolves.toBe('another worker')
  })
})

describe('a call of an own function without a marked schema, while the worker is connected', () => {
  it('goes to the engine at once, before the answer to the registration', async () => {
    const { sdk, socket } = worker()
    socket.open(PUBLICATION)
    sdk.registerFunction('orders::created', handler)
    void sdk.call({ function_id: 'orders::created', payload: 1, ...VOID })
    expect(wire(socket)).toEqual([HANDSHAKE, 'registerfunction orders::created', 'invokefunction orders::created'])
  })

  it('returns the answer of the worker that owns the id when the engine refused the registration', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const { sdk, socket } = worker()
    socket.open(PUBLICATION)
    sdk.registerFunction('orders::created', () => 'mine')
    socket.deliver({
      type: 'registrationrejected',
      code: 'FUNCTION_NAMESPACE_CONFLICT',
      namespace: 'default',
      function_id: 'orders::created',
      owner_worker_id: 'worker-a',
      publication_id: socket.framesOf('registerfunction')[0].publication_id,
    })
    const call = sdk.call({ function_id: 'orders::created', payload: 'x' })
    call.catch(() => undefined)
    const [sent] = calls(socket)
    expect(sent).toMatchObject({ function_id: 'orders::created', data: 'x' })
    socket.deliver({ type: 'invocationresult', invocation_id: sent.invocation_id, result: 'from worker A' })
    await expect(call).resolves.toBe('from worker A')
  })

  it('goes to the engine when the registration was removed while a pipe of the payload was made', async () => {
    const { sdk, socket } = worker()
    socket.open(PUBLICATION)
    const ref = sdk.registerFunction('orders::import', handler, { localDispatch: false })
    const call = sdk.call({ function_id: 'orders::import', payload: Readable.from(['row']) })
    call.catch(() => undefined)
    const [create] = calls(socket)
    expect(create.function_id).toBe('engine::channels::create')
    ref.unregister()
    socket.deliver({
      type: 'invocationresult',
      invocation_id: create.invocation_id,
      result: {
        reader: { direction: 'read', channel_id: 'pipe', access_key: 'r' },
        writer: { direction: 'write', channel_id: 'pipe', access_key: 'w' },
      },
    })
    await fake.settle()
    const sent = calls(socket)[1]
    expect(sent).toMatchObject({ function_id: 'orders::import', data: { channel_id: 'pipe', direction: 'read' } })
    socket.deliver({ type: 'invocationresult', invocation_id: sent.invocation_id, result: 'another worker' })
    await expect(call).resolves.toBe('another worker')
  })
})

describe('a void call of an own function with a marked schema', () => {
  it.each(['call', 'callFunctionRef'])('that is not sent is logged and ends no process, by %s', async (by) => {
    fake.fakeClock()
    const error = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const { sdk, socket } = worker()
    const function_id = 'orders::notify'
    const send = () =>
      by === 'call'
        ? sdk.call({ function_id, payload: null, timeoutMs: 20, ...VOID })
        : callFunctionRef(payloadFunctionRef(function_id), null, { timeoutMs: 20, ...VOID })
    sdk.registerFunction(function_id, handler, { request_format: functionRefSchema() })
    sdk.registerFunction('orders::run', () => {
      void send()
      return send().catch((e) => e.code)
    })
    socket.open(PUBLICATION)
    socket.accept('orders::run')
    const awaited = sdk.call({ function_id: 'orders::run', payload: null })
    await fake.settle()
    await fake.elapse(20)
    await expect(awaited).resolves.toBe('TIMEOUT')
    await fake.settle()
    expect(unhandled).toEqual([])
    expect(error).toHaveBeenCalledWith(
      expect.stringContaining(function_id),
      expect.objectContaining({ code: 'TIMEOUT' }),
    )
    socket.accept(function_id)
    expect(calls(socket)).toEqual([])
  })
})

it('a void call after the engine refused the worker rejects, and ends no process when nobody awaits it', async () => {
  vi.spyOn(console, 'error').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open(null)
  socket.deliver({
    type: 'registrationrejected',
    code: 'WORKER_NAMESPACE_CONFLICT',
    namespace: 'default',
    owner_worker_id: 'other',
  })
  const request = { function_id: 'orders::first', payload: null, ...VOID }
  void sdk.call(request)
  await expect(sdk.call(request)).rejects.toMatchObject({ code: 'WORKER_NAMESPACE_CONFLICT' })
  await fake.settle()
  expect(unhandled).toEqual([])
})

describe('a call of an own function that the listener renames', () => {
  /** The engine's answer to a registration: it holds the function as `tenant::…`, and routes the calls. */
  const rename = (socket: FakeSocket, id: string, engineId = `tenant::${id}`) =>
    socket.deliver({
      ...fake.functionRegistered(engineId, [], { local_dispatch: false }),
      publication_id: socket.publicationId(id),
    })
  const names = (socket: FakeSocket) => calls(socket).map((f) => f.function_id)

  it('uses the name of the engine once it is known, and the first call waits for nothing', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('orders::created', handler)
    socket.open(PUBLICATION)
    const request = { function_id: 'orders::created', payload: null }
    void sdk.call({ ...request, ...VOID })
    expect(names(socket)).toEqual(['orders::created'])

    rename(socket, 'orders::created')
    void sdk.call({ ...request, ...VOID })
    void sdk.call({ ...request, action: CallAction.Enqueue({ queue: 'jobs' }) }).catch(() => undefined)
    const answer = sdk.call(request)
    // Another namespace has other functions.
    void sdk.call({ ...request, namespace: 'elsewhere', ...VOID })
    expect(names(socket).slice(1)).toEqual([...Array(3).fill('tenant::orders::created'), 'orders::created'])
    const { invocation_id } = calls(socket)[3]
    socket.deliver({ type: 'invocationresult', invocation_id, result: 'ok' })
    await expect(answer).resolves.toBe('ok')
  })

  it('uses the last known name for the calls of a reconnect, right after the registrations', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('orders::created', handler)
    // Its own name is the one that the engine gave to the other function.
    sdk.registerFunction('tenant::orders::created', handler)
    socket.open(PUBLICATION)
    rename(socket, 'orders::created')
    rename(socket, 'tenant::orders::created')
    socket.drop()
    void sdk.call({ function_id: 'orders::created', payload: null, ...VOID })
    await fake.elapse(30)
    const next = fake.lastSocket()
    next.open(PUBLICATION)
    expect(wire(next).slice(-3)).toEqual([
      'registerfunction orders::created',
      'registerfunction tenant::orders::created',
      'invokefunction tenant::orders::created',
    ])
    rename(next, 'orders::created', 'other::orders::created')
    void sdk.call({ function_id: 'orders::created', payload: null, ...VOID })
    expect(names(next).slice(1)).toEqual(['other::orders::created'])
  })

  it('uses the name of the code when the engine refused the registration', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const { sdk, socket } = worker()
    socket.open(PUBLICATION)
    sdk.registerFunction('orders::created', handler)
    socket.deliver({
      type: 'registrationrejected',
      code: 'FUNCTION_NAMESPACE_CONFLICT',
      namespace: 'default',
      function_id: 'tenant::orders::created',
      owner_worker_id: 'worker-a',
      publication_id: socket.publicationId('orders::created'),
    })
    void sdk.call({ function_id: 'orders::created', payload: null, ...VOID })
    expect(names(socket)).toEqual(['orders::created'])
  })

  it('uses the name of the engine from a handler that was called with limits', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('orders::created', handler)
    sdk.registerFunction('orders::run', () => sdk.call({ function_id: 'orders::created', payload: null, ...VOID }))
    socket.open(PUBLICATION)
    rename(socket, 'orders::created')
    rename(socket, 'orders::run')
    const publication_id = socket.publicationId('orders::run')
    const run = fake.invokeFunction('tenant::orders::run', null, { invocation_id: 'run' })
    socket.deliver({ ...run, publication_id, fx_context: 'limits' })
    await fake.settle()
    expect(calls(socket)).toMatchObject([{ function_id: 'tenant::orders::created', fx_context: 'limits' }])
  })
})

describe('the order of the frames on a connection', () => {
  it('sends what the user code did before the hello after the registrations, in its order', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    sdk.registerFunction('me::cb', handler)
    sdk.observe('orders::created', 'me::cb', { id: 'before-open' })
    void sdk.call({ function_id: 'orders::first', payload: null, ...VOID })
    socket.open(null)
    void sdk.call({ function_id: 'orders::calls-back', payload: { cb: 'me::cb' }, ...VOID })
    sdk.observe('orders::paid', 'me::cb', { id: 'after-open' })
    const answer = sdk.call({ function_id: 'orders::second', payload: null })
    sdk.registerFunction('me::late', handler)
    expect(wire(socket)).toEqual([HANDSHAKE])

    hello(socket)
    expect(wire(socket)).toEqual([
      HANDSHAKE,
      'registerfunction me::cb',
      'registerfunction me::late',
      'observe before-open',
      'invokefunction orders::first',
      'invokefunction orders::calls-back',
      'observe after-open',
      'invokefunction orders::second',
    ])
    const { invocation_id } = calls(socket)[2]
    socket.deliver({ type: 'invocationresult', invocation_id, result: 'ok' })
    await expect(answer).resolves.toBe('ok')

    // From here on a call waits for nothing.
    void sdk.call({ function_id: 'orders::third', payload: null, ...VOID })
    expect(wire(socket).slice(-1)).toEqual(['invokefunction orders::third'])
  })

  it('does the same on a reconnect: the identity, the registrations, the observers it had, then the rest', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let finish: (value: unknown) => void = () => undefined
    sdk.registerFunction('me::slow', () => new Promise((resolve) => (finish = resolve)))
    const old = sdk.observe('orders::created', 'me::slow', { id: 'old' })
    sdk.observe('orders::created', 'me::slow', { id: 'kept' })
    socket.open()
    socket.deliver(fake.invokeFunction('me::slow', null, { invocation_id: 'running' }))
    socket.drop()

    void sdk.call({ function_id: 'orders::first', payload: null, ...VOID })
    void old.dispose()
    sdk.observe('orders::paid', 'me::slow', { id: 'old' })
    await fake.elapse(30)
    const next = fake.lastSocket()
    next.open(null)
    finish('done')
    await fake.settle()
    void sdk.call({ function_id: 'orders::second', payload: null, ...VOID })
    expect(wire(next)).toEqual(['reattach worker-1', HANDSHAKE])

    hello(next, fake.ENGINE_FEATURES, 'worker-2')
    expect(wire(next)).toEqual([
      'reattach worker-1',
      HANDSHAKE,
      'registerfunction me::slow',
      'observe kept',
      'invokefunction orders::first',
      'unobserve old',
      'observe old',
      'invocationresult me::slow',
      'invokefunction orders::second',
    ])
  })

  it('sends one observe for an id that was observed again before the hello', () => {
    const { sdk, socket } = worker()
    void sdk.observe('orders::created', 'me::cb', { id: 'again' }).dispose()
    sdk.observe('orders::paid', 'me::cb', { id: 'again' })
    socket.open()
    expect(socket.framesOf('observe')).toMatchObject([{ id: 'again', source: { function_id: 'orders::paid' } }])
    expect(socket.framesOf('unobserve')).toEqual([])
  })

  it('counts the wait in the timeout of the call, and does not send a call that timed out', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    socket.open(null)
    const late = expect(sdk.call({ function_id: 'orders::first', payload: null, timeoutMs: 50 })).rejects.toMatchObject(
      { code: 'TIMEOUT', message: 'TIMEOUT: invocation timed out after 50ms' },
    )
    await fake.elapse(50)
    await late
    hello(socket)
    expect(calls(socket)).toEqual([])
  })

  it('an engine that sends no hello gets the calls after 10 s, and the rest when the hello comes', async () => {
    fake.fakeClock()
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const { sdk, socket } = worker()
    sdk.registerFunction('me::cb', handler)
    void sdk.call({ function_id: 'orders::first', payload: null, ...VOID })
    socket.open(null)
    sdk.observe('orders::created', 'me::cb', { id: 'one' })
    const second = sdk.call({ function_id: 'orders::second', payload: null })
    await fake.elapse(9_000)
    expect(wire(socket)).toEqual([HANDSHAKE])
    await fake.elapse(1_000)
    expect(calls(socket).map((f) => f.function_id)).toEqual(['orders::first', 'orders::second'])
    void sdk.call({ function_id: 'orders::third', payload: null, ...VOID })
    expect(calls(socket)).toHaveLength(3)
    socket.deliver({ type: 'invocationresult', invocation_id: calls(socket)[1].invocation_id, result: 'ok' })
    await expect(second).resolves.toBe('ok')

    socket.clear()
    hello(socket)
    expect(wire(socket)).toEqual(['registerfunction me::cb', 'observe one'])
  })

  it('keeps the calls for the next connection when the socket closes before the hello', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    socket.open(null)
    void sdk.call({ function_id: 'orders::first', payload: null, ...VOID })
    socket.drop()
    await fake.elapse(30)
    const next = fake.lastSocket()
    next.open()
    expect(calls(socket)).toEqual([])
    expect(calls(next).map((f) => f.function_id)).toEqual(['orders::first'])
  })

  it('shutdown() sends a void call that still waits for the hello', async () => {
    const { sdk, socket } = worker()
    socket.open(null)
    await sdk.call({ function_id: 'orders::first', payload: null, ...VOID })
    await sdk.shutdown()
    expect(calls(socket).map((f) => f.function_id)).toEqual(['orders::first'])
  })
})
