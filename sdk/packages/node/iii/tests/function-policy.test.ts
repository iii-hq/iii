import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { Readable } from 'node:stream'
import { afterEach, expect, it, vi } from 'vitest'
import publication from '../../../../fixtures/fx/publication-v1.json'
import type { FxFunctionBound, IIIClient, PayloadFunctionRef } from '../src/index'
import type { FakeSocket } from './observe-fake-engine'

vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
// The default CI setup imports the real SDK before this suite installs its socket mock.
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { inputFromRef, outputFromRef } = await import('../src/call-streams')
const { CallAction, callFunctionRef, fn, functionRefSchema, payloadFunctionRef, registerWorker } = await import(
  '../src/index'
)

const POLICY = 'fx.function-policy.v1'
const CONTEXT = 'fx.context.v1'
const supported = [...fake.ENGINE_FEATURES, CONTEXT, POLICY, publication.feature]
const clients: IIIClient[] = []
const definitions: { unregister(): void }[] = []
let fixtureDir: string | undefined

const handler = () => null
const plain = { type: 'string' } as const
const regs = (socket: FakeSocket) => socket.framesOf('registerfunction')
const ids = (socket: FakeSocket) => regs(socket).map((frame) => frame.id)
const calls = (socket: FakeSocket) =>
  socket.framesOf('invokefunction').filter((f) => f.function_id !== 'engine::workers::register')

function acknowledge(socket: FakeSocket, features?: string[]) {
  socket.deliver({ type: 'workerregistered', worker_id: 'worker-1', reattach_token: 'token-1', features })
}

function worker() {
  const sdk = registerWorker('ws://function-policy.test', {
    otel: { enabled: false },
    enableMetricsReporting: false,
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
  })
  clients.push(sdk)
  return { sdk, socket: fake.lastSocket() }
}

afterEach(async () => {
  for (const ref of definitions.splice(0)) ref.unregister()
  for (const sdk of clients.splice(0)) await sdk.shutdown()
  if (fixtureDir) rmSync(fixtureDir, { recursive: true, force: true })
  fixtureDir = undefined
  vi.unstubAllEnvs()
  vi.restoreAllMocks()
  vi.useRealTimers()
})

it('retains fn bounds and wire schemas across supported, downgraded, and upgraded sockets', async () => {
  fake.fakeClock()
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  const bound = { grade: 'declared', effects: { read: ['orders'] }, unknown: ['orders::get'] } satisfies FxFunctionBound
  const schema = {
    type: 'object' as const,
    properties: { callback: { $ref: '#/$defs/callback' } },
    $defs: { callback: functionRefSchema() },
    required: ['callback'],
  }
  const ref = fn(handler, { function_id: 'orders::bounded', bound, request_format: schema })
  definitions.push(ref)
  expect(ref.id).toBe('orders::bounded')
  expect(ref.onObserverAdded(null)).toBe(ref)
  bound.effects.read[0] = 'changed-before-client'
  schema.$defs.callback.type = 'number' as 'string'

  const { sdk, socket } = worker()
  sdk.registerFunction('orders::ordinary', handler, { request_format: plain })
  socket.open(null)
  expect(ids(socket)).toEqual([])
  acknowledge(socket, supported)
  const snapshot = regs(socket).find((frame) => frame.id === ref.id)!
  expect(regs(socket).find((frame) => frame.id === 'orders::ordinary')).not.toHaveProperty('bound')
  expect(snapshot).toMatchObject({
    id: ref.id,
    bound: { grade: 'declared', effects: { read: ['orders'] }, unknown: ['orders::get'] },
    request_format: { $defs: { callback: { type: 'string', 'x-iii-function-ref': true } }, required: ['callback'] },
  })
  expect(socket.framesOf('invokefunction')[0].data).toMatchObject({ features: expect.arrayContaining([CONTEXT]) })
  expect(socket.framesOf('invokefunction')[0].data).not.toMatchObject({ features: expect.arrayContaining([POLICY]) })

  socket.drop()
  await fake.elapse(30)
  const older = fake.lastSocket()
  expect(older).not.toBe(socket)
  older.open(null)
  expect(ids(older)).toEqual([])
  acknowledge(older, [...fake.ENGINE_FEATURES, CONTEXT])
  // Changing hooks goes through another registration path and must not bypass the gate.
  ref.onObservationMatch(() => true).onObservationMatch(null)
  expect(ids(older)).toEqual(['orders::ordinary'])
  expect(warn).toHaveBeenCalledWith(expect.stringContaining(POLICY))

  older.drop()
  await fake.elapse(30)
  const upgraded = fake.lastSocket()
  upgraded.open(null)
  expect(ids(upgraded)).toEqual([])
  acknowledge(upgraded, supported)
  expect(regs(upgraded).map(({ publication_id, ...rest }) => rest)).toEqual(regs(socket).map(({ publication_id, ...rest }) => rest))
  expect(upgraded.publicationId(ref.id)).not.toBe(snapshot.publication_id)
  ref.unregister()
  expect(upgraded.framesOf('unregisterfunction')).toEqual([expect.objectContaining({ id: ref.id })])
})

it('gates late registrations, even for unsupported marked schema shapes, and keeps unmarked data ordinary', () => {
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open('legacy')
  sdk.registerFunction('orders::named', handler, { bound: 'read-only' })
  sdk.registerFunction('orders::root-ref', handler, { request_format: functionRefSchema() })
  sdk.registerFunction('orders::unsafe-shape', handler, {
    request_format: { oneOf: [plain, { $ref: 'https://schema.invalid/ref', ...functionRefSchema() }] },
  })
  sdk.registerFunction('orders::response-only', handler, { response_format: functionRefSchema() })
  sdk.registerFunction('orders::data-key', handler, {
    request_format: {
      type: 'object',
      properties: { 'x-iii-function-ref': plain },
      default: { 'x-iii-function-ref': true },
    },
  })
  const cancelled = sdk.registerFunction('orders::cancelled', handler, { bound: 'enforced' })
  cancelled.unregister()
  expect(socket.framesOf('unregisterfunction')).toEqual([])
  expect(ids(socket)).toEqual(['orders::response-only', 'orders::data-key'])
  expect(warn).toHaveBeenCalledTimes(4)
})

it('requires both capabilities when an observer hook also needs observe.v2', () => {
  vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  const ref = sdk.registerFunction('orders::combined', handler, { bound: 'enforced' })
  ref.onObservationMatch(() => true)
  socket.open([POLICY, CONTEXT, publication.feature, 'observe.v1'])
  expect(regs(socket)).toEqual([])
  ref.onObservationMatch(null)
  expect(regs(socket)).toEqual([expect.objectContaining({ id: ref.id, bound: 'enforced' })])
})

it('detects policy in the final request schema while explicit plain options still take precedence', () => {
  fixtureDir = mkdtempSync(join(tmpdir(), 'iii-function-policy-'))
  const file = join(fixtureDir, 'interface.json')
  const fromInterface = functionRefSchema()
  writeFileSync(
    file,
    JSON.stringify({
      functions: ['fallback', 'override'].map((name) => ({
        id: `orders::${name}`,
        request: fromInterface,
        response: plain,
        effects: [],
        grade: 'declared',
        laws: [],
      })),
    }),
  )
  vi.stubEnv('III_INTERFACE', file)
  const { sdk, socket } = worker()
  sdk.registerFunction('orders::fallback', handler)
  sdk.registerFunction('orders::override', handler, { request_format: plain })
  socket.open(null)
  expect(regs(socket)).toEqual([])
  acknowledge(socket, supported)
  expect(regs(socket)[1]).toMatchObject({ id: 'orders::override', request_format: plain, response_format: plain })
  expect(regs(socket)[0]).toMatchObject({
    id: 'orders::fallback',
    request_format: fromInterface,
    response_format: plain,
  })
})

it.each([
  null,
  '',
  {},
  { effects: {} },
  { grade: 'declared' },
  { grade: 'unknown', effects: {} },
  { grade: 'declared', effects: {}, name: 'read-only' },
  { grade: 'declared', effects: null },
  { grade: 'declared', effects: { io: false } },
  { grade: 'declared', effects: {}, unknown: null },
])('rejects a malformed bound before retaining it: %j', (bound) => {
  const { sdk, socket } = worker()
  socket.open(supported)
  const options = { bound: bound as FxFunctionBound }
  expect(() => fn(handler, { function_id: 'orders::invalid', ...options })).toThrow(/bound/)
  expect(() => sdk.registerFunction('orders::invalid', handler, options)).toThrow(/bound/)
  expect(regs(socket)).toEqual([])
  sdk.registerFunction('orders::invalid', handler, { bound: { grade: 'declared', effects: {} } })
  expect(regs(socket)[0].bound).toEqual({ grade: 'declared', effects: {} })
})

it('keeps the connection and ordinary handlers alive after the engine refuses policy', async () => {
  vi.spyOn(console, 'error').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open(supported)
  const unresolved = vi.fn(handler)
  sdk.registerFunction('orders::unassigned', unresolved, { bound: 'not-assigned' })
  expect(regs(socket)[0].bound).toBe('not-assigned')
  socket.deliver({
    type: 'registrationrejected',
    code: 'INVALID_FUNCTION_POLICY',
    namespace: 'default',
    function_id: 'orders::unassigned',
    publication_id: socket.publicationId('orders::unassigned'),
    owner_worker_id: '',
  })
  expect(sdk.getConnectionState()).toBe('connected')
  sdk.registerFunction('orders::still-ready', () => 'ready')
  socket.deliver(fake.invokeFunction('orders::unassigned', null, { invocation_id: 'refused' }))
  socket.deliver(fake.invokeFunction('orders::still-ready', null, { invocation_id: 'ordinary' }))
  await fake.settle()
  expect(unresolved).not.toHaveBeenCalled()
  expect(fake.resultOf(socket, 'refused')?.error).toMatchObject({ code: 'FX_DENIED' })
  expect(fake.resultOf(socket, 'ordinary')?.result).toBe('ready')
})

it('routes policy-bearing functions and typed references with the current socket context and call options', async () => {
  const { sdk, socket } = worker()
  const other = worker()
  const target = vi.fn(handler)
  sdk.registerFunction('orders::target', target)
  const ref = payloadFunctionRef<{ sku: string }, number>('orders::target')
  const payload = { ref }
  expect(JSON.stringify(payload)).toBe('{"ref":"orders::target"}')
  expect(functionRefSchema()).toEqual({ type: 'string', 'x-iii-function-ref': true })
  sdk.registerFunction(
    'orders::source',
    async ({ ref }: { ref: PayloadFunctionRef<{ sku: string }, number> }) => {
      await Promise.resolve()
      await callFunctionRef(ref, { sku: 'void' }, { action: CallAction.Void() })
      return callFunctionRef(
        ref,
        { sku: 'direct' },
        { metadata: { from: 'test' }, namespace: 'default', timeoutMs: 5000 },
      )
    },
    { request_format: { type: 'object', properties: { ref: functionRefSchema() }, required: ['ref'] } },
  )
  socket.open(supported)
  other.socket.open(supported)
  socket.accept('orders::source')
  socket.accept('orders::target')
  await sdk.call({ function_id: 'orders::source', payload, action: CallAction.Void() })
  expect(calls(socket)).toEqual([expect.objectContaining({ function_id: 'orders::source', data: payload })])
  const publication_id = socket.publicationId('orders::source')
  socket.clear()
  socket.deliver({ ...fake.invokeFunction('orders::source', payload, { invocation_id: 'live' }), publication_id, fx_context: 'scoped' })
  await fake.settle()
  expect(target).not.toHaveBeenCalled()
  expect(calls(other.socket)).toEqual([])
  expect(calls(socket)).toEqual([
    expect.objectContaining({
      function_id: ref,
      data: { sku: 'void' },
      action: { type: 'void' },
      fx_context: 'scoped',
    }),
    expect.objectContaining({
      function_id: ref,
      data: { sku: 'direct' },
      metadata: { from: 'test' },
      namespace: 'default',
      fx_context: 'scoped',
      caller: expect.objectContaining({ function_id: 'orders::source' }),
    }),
  ])
  const [, child] = calls(socket)
  socket.deliver({ type: 'invocationresult', invocation_id: child.invocation_id, result: 19 })
  await fake.settle()
  expect(fake.resultOf(socket, 'live')).toMatchObject({ result: 19 })
})

it('resolves a payload reference to an engine or configuration function in the worker namespace', async () => {
  const sdk = registerWorker('ws://function-policy.test', {
    namespace: 'scoped',
    otel: { enabled: false },
    enableMetricsReporting: false,
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
  })
  clients.push(sdk)
  const socket = fake.lastSocket()
  const refs = ['configuration::custom', 'engine::queue::list_topics'].map((id) => payloadFunctionRef(id))
  sdk.registerFunction(
    'orders::source',
    async () => {
      for (const ref of refs) void callFunctionRef(ref, {}).catch(() => undefined)
      return null
    },
    { request_format: { type: 'object', properties: { ref: functionRefSchema() } } },
  )
  socket.open(supported)
  socket.accept('orders::source', { namespace: 'scoped' })
  await fake.settle()
  const publication_id = socket.publicationId('orders::source')
  socket.clear()
  socket.deliver({ ...fake.invokeFunction('orders::source', {}, { invocation_id: 'live', namespace: 'scoped' }), publication_id, fx_context: 'scoped' })
  await fake.settle()
  expect(calls(socket)).toEqual([
    expect.objectContaining({ function_id: 'configuration::custom', namespace: 'scoped' }),
    expect.objectContaining({ function_id: 'engine::queue::list_topics', namespace: 'scoped' }),
  ])
})

it('refuses an HTTP invocation with a bound or a marked request schema at registration', () => {
  const { sdk, socket } = worker()
  const invocation = { url: 'http://127.0.0.1:0/unused' }
  const message = 'Function policy is not supported for external HTTP invocations'
  expect(() => sdk.registerFunction('orders::http-bound', invocation, { bound: 'read-only' })).toThrow(message)
  expect(() =>
    sdk.registerFunction('orders::http-marked', invocation, {
      request_format: { type: 'object', properties: { ref: functionRefSchema() } },
    }),
  ).toThrow(message)
  socket.open(supported)
  expect(ids(socket)).toEqual([])
})

it('does not create or choose a client for a payload reference when the current client is ambiguous', async () => {
  const first = worker().socket
  const second = worker().socket
  first.open(supported)
  second.open(supported)
  const previous = fake.sockets().length

  await expect(callFunctionRef(payloadFunctionRef('orders::target'), null)).rejects.toThrow(
    'iii clients and no handler runs here',
  )
  expect(fake.sockets()).toHaveLength(previous)
  expect(calls(first)).toEqual([])
  expect(calls(second)).toEqual([])
})

it('holds owned policy calls until the exact publication is confirmed, then sends them in order', async () => {
  const { sdk, socket } = worker()
  const target = vi.fn(handler)
  const function_id = 'orders::marked'
  sdk.registerFunction(function_id, target, { request_format: functionRefSchema() })
  const first = sdk.call({ function_id, payload: 'first' })
  await sdk.call({ function_id: 'orders::ordinary', payload: null, action: CallAction.Void() })
  socket.open(null)
  const afterOpen = sdk.call({ function_id, payload: 'second', action: CallAction.Void() })
  const enqueued = sdk.call({ function_id, payload: 'third', action: CallAction.Enqueue({ queue: 'jobs' }) })
  await sdk.call({ function_id, namespace: 'elsewhere', payload: null, action: CallAction.Void() })
  expect(regs(socket)).toEqual([])
  expect(calls(socket)).toMatchObject([
    { function_id: 'orders::ordinary', action: { type: 'void' } },
    { function_id, namespace: 'elsewhere' },
  ])

  socket.clear()
  acknowledge(socket, supported)
  expect(socket.frames()).toMatchObject([{ type: 'registerfunction', id: function_id }])
  socket.accept(function_id, { namespace: 'elsewhere' })
  socket.deliver(fake.functionRegistered('orders::ordinary'))
  expect(calls(socket)).toEqual([])
  socket.accept(function_id, { revision: 1 })
  expect(socket.frames()).toMatchObject([
    { type: 'registerfunction', id: function_id },
    { type: 'invokefunction', function_id, data: 'first', invocation_id: expect.any(String) },
    { type: 'invokefunction', function_id, data: 'second', action: { type: 'void' } },
    {
      type: 'invokefunction',
      function_id,
      data: 'third',
      action: { type: 'enqueue' },
      invocation_id: expect.any(String),
    },
  ])
  const [direct, fireAndForget, enqueue] = calls(socket)
  expect(fireAndForget).not.toHaveProperty('invocation_id')
  expect(target).not.toHaveBeenCalled()
  socket.deliver({ type: 'invocationresult', invocation_id: direct.invocation_id, result: 'ok' })
  socket.deliver({
    type: 'invocationresult',
    invocation_id: enqueue.invocation_id,
    result: { messageReceiptId: 'job' },
  })
  await expect(Promise.all([first, afterOpen, enqueued])).resolves.toEqual([
    'ok',
    undefined,
    { messageReceiptId: 'job' },
  ])
})

it('does not let old capabilities or a failed registration write release a self-call on reconnect', async () => {
  fake.fakeClock()
  vi.spyOn(console, 'error').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  const function_id = 'orders::bounded'
  sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  socket.open(supported)
  socket.accept(function_id)
  socket.drop()
  const call = sdk.call({ function_id, payload: null, action: CallAction.Void() })
  await fake.elapse(30)
  const second = fake.lastSocket()
  second.open(null)
  expect(ids(second)).toEqual([])
  expect(calls(second)).toEqual([])
  vi.spyOn(second, 'send').mockImplementationOnce(() => {
    throw new Error('write failed')
  })
  acknowledge(second, supported)
  expect(ids(second)).toEqual([])
  expect(calls(second)).toEqual([])

  second.drop()
  await fake.elapse(30)
  const third = fake.lastSocket()
  third.open(null)
  expect(ids(third)).toEqual([])
  expect(calls(third)).toEqual([])
  third.clear()
  acknowledge(third, supported)
  socket.accept(function_id) // A receipt on the retired socket.
  third.deliver({ ...fake.functionRegistered(function_id), publication_id: socket.publicationId(function_id) })
  expect(third.publicationId(function_id)).not.toBe(socket.publicationId(function_id))
  expect(calls(third)).toEqual([])
  third.accept(function_id)
  await expect(call).resolves.toBeUndefined()
  expect(third.frames()).toMatchObject([
    { type: 'registerfunction', id: function_id },
    { type: 'invokefunction', function_id, action: { type: 'void' } },
  ])
})

it('refuses owned policy calls on downgrade without sending them or replaying them on upgrade', async () => {
  fake.fakeClock()
  vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  const target = vi.fn(handler)
  const function_id = 'orders::bounded'
  sdk.registerFunction(function_id, target, { bound: 'read-only' })
  const request = { function_id, payload: null }
  const before = expect(sdk.call(request)).rejects.toMatchObject({ code: 'UNSUPPORTED', function_id })
  socket.open([...fake.ENGINE_FEATURES, CONTEXT])
  await before
  await expect(sdk.call({ ...request, action: CallAction.Void() })).rejects.toMatchObject({ code: 'UNSUPPORTED' })
  expect(ids(socket)).toEqual([])
  expect(calls(socket)).toEqual([])
  expect(target).not.toHaveBeenCalled()
  socket.drop()
  await fake.elapse(30)
  const next = fake.lastSocket()
  next.open(supported)
  expect(ids(next)).toEqual([function_id])
  expect(calls(next)).toEqual([])
})

it('bounds held calls and never sends timed-out, unregistered, or shutdown calls', async () => {
  fake.fakeClock()
  const { sdk, socket } = worker()
  const function_id = 'orders::bounded'
  const ref = sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  const request = { function_id, payload: null }
  const timedOut = Promise.allSettled(Array.from({ length: 256 }, () => sdk.call({ ...request, timeoutMs: 10 })))
  await expect(sdk.call(request)).rejects.toMatchObject({ code: 'QUEUE_FULL' })
  socket.open(null)
  await fake.elapse(10)
  expect(await timedOut).toEqual(
    Array.from({ length: 256 }, () => ({ status: 'rejected', reason: expect.objectContaining({ code: 'TIMEOUT' }) })),
  )
  const cancelled = expect(sdk.call(request)).rejects.toMatchObject({ code: 'function_not_found' })
  ref.unregister()
  await cancelled
  sdk.registerFunction(function_id, handler)
  acknowledge(socket, supported)
  expect(calls(socket)).toEqual([])

  const pending = worker()
  pending.sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  const shutdown = expect(pending.sdk.call(request)).rejects.toThrow('iii is shutting down')
  await pending.sdk.shutdown()
  await shutdown
  expect(calls(pending.socket)).toEqual([])
})

function refuse(socket: FakeSocket, id: string, code: string) {
  socket.deliver({
    type: 'registrationrejected',
    function_id: id,
    namespace: 'default',
    code,
    owner_worker_id: 'other',
    publication_id: socket.publicationId(id),
  })
}

it.each([
  'FUNCTION_NAMESPACE_CONFLICT',
  'INVALID_FUNCTION_POLICY',
])('fails held and later calls locally on %s', async (code) => {
  vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  vi.spyOn(console, 'error').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open(supported)
  const function_id = 'orders::bounded'
  sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  const pending = expect(sdk.call({ function_id, payload: null })).rejects.toMatchObject({ code, function_id })
  refuse(socket, function_id, code)
  await pending
  await expect(sdk.call({ function_id, payload: null, action: CallAction.Void() })).rejects.toMatchObject({ code })
  await sdk.call({ function_id: 'orders::ordinary', payload: 'ready', action: CallAction.Void() })
  expect(calls(socket)).toMatchObject([{ function_id: 'orders::ordinary', data: 'ready' }])
})

it.each([
  'ack',
  'rejection',
  'ordinary ack',
])('does not confirm a replacement from the old publication: %s', async (reply) => {
  vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open(supported)
  const function_id = 'orders::reused'
  const old = sdk.registerFunction(function_id, handler, reply === 'ordinary ack' ? {} : { bound: 'read-only' })
  const previous = socket.publicationId(function_id)
  old.unregister()
  sdk.registerFunction(function_id, handler, { bound: 'enforced' })
  const call = sdk.call({ function_id, payload: 'new', action: CallAction.Void() })
  socket.deliver(reply === 'rejection'
    ? { type: 'registrationrejected', code: 'FUNCTION_NAMESPACE_CONFLICT', namespace: 'default', function_id, publication_id: previous }
    : { ...fake.functionRegistered(function_id), publication_id: previous })
  expect(ids(socket)).toEqual([function_id, function_id])
  expect(calls(socket)).toEqual([])
  // The engine can drop an unused observer entry, so revisions can restart.
  socket.accept(function_id, { revision: 1 })
  await expect(call).resolves.toBeUndefined()
  expect(calls(socket)).toMatchObject([{ function_id, data: 'new' }])
})

it('does not wait for an ack for plain HTTP', async () => {
  const { sdk, socket } = worker()
  socket.open(supported)
  const plain = sdk.registerFunction('orders::http', { url: 'https://unused.invalid' })
  await sdk.call({ function_id: plain.id, payload: null, action: CallAction.Void() })
  expect(calls(socket)).toMatchObject([{ function_id: plain.id }])
})

it('publishes the replacement without a prior HTTP success receipt on the same socket', async () => {
  const { sdk, socket } = worker()
  socket.open(supported)
  const function_id = 'orders::http-to-handler'
  const internal = sdk as IIIClient & { publications: Map<string, unknown>; effectiveFunctions: Map<string, unknown> }
  for (let i = 0; i < 8; i++) {
    sdk.registerFunction(function_id, { url: 'https://unused.invalid' }).unregister()
  }
  expect(internal.publications.size).toBe(0)
  expect(internal.effectiveFunctions.size).toBe(0)
  sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  const request = { function_id, payload: null, action: CallAction.Void() }
  const live = sdk.call(request)
  expect(ids(socket)).toHaveLength(9)
  expect(calls(socket)).toEqual([])
  socket.accept(function_id)
  await expect(live).resolves.toBeUndefined()
  expect(calls(socket)).toHaveLength(1)
})

it('releases a pipe allocated after another pipe in the same unsent call failed', async () => {
  const { sdk, socket } = worker()
  socket.open(supported)
  const result = expect(
    sdk.call({ function_id: 'orders::remote', payload: [Readable.from(['first']), Readable.from(['second'])] }),
  ).rejects.toMatchObject({ code: 'pipe_error' })
  const [first, second] = calls(socket)
  socket.deliver({
    type: 'invocationresult',
    invocation_id: first.invocation_id,
    error: { code: 'pipe_error', message: 'pipe creation refused' },
  })
  await result
  socket.deliver({
    type: 'invocationresult',
    invocation_id: second.invocation_id,
    result: {
      reader: { direction: 'read', channel_id: 'late-pipe', access_key: 'r' },
      writer: { direction: 'write', channel_id: 'late-pipe', access_key: 'w' },
    },
  })
  await fake.settle()
  const [reader, writer] = fake.sockets().slice(-2)
  const readerClose = vi.spyOn(reader, 'close')
  const writerClose = vi.spyOn(writer, 'close')
  for (const end of [reader, writer]) {
    expect(end.url).toContain('/ws/channels/late-pipe?')
    end.readyState = 1
    end.emit('open')
  }
  await fake.settle()
  expect(readerClose).toHaveBeenCalledWith(1000, 'channel_close')
  expect(writerClose).toHaveBeenCalledWith(1011, expect.any(String))
  expect(calls(socket).map((call) => call.function_id)).toEqual([
    'engine::channels::create',
    'engine::channels::create',
  ])
})

it('does not send a policy call to a replacement installed while its pipe was being created', async () => {
  const { sdk, socket } = worker()
  socket.open(supported)
  const function_id = 'orders::stream'
  const old = sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  socket.accept(function_id)
  const source = Readable.from(['not sent'])
  const result = expect(sdk.call({ function_id, payload: source })).rejects.toMatchObject({
    code: 'function_not_found',
  })
  const [create] = calls(socket)
  expect(create.function_id).toBe('engine::channels::create')
  old.unregister()
  sdk.registerFunction(function_id, handler)
  socket.accept(function_id)
  socket.deliver({
    type: 'invocationresult',
    invocation_id: create.invocation_id,
    result: {
      reader: { direction: 'read', channel_id: 'new-pipe', access_key: 'r' },
      writer: { direction: 'write', channel_id: 'new-pipe', access_key: 'w' },
    },
  })
  await result
  expect(calls(socket)).toHaveLength(1)
  expect(source.destroyed).toBe(true)
  const channel = fake.lastSocket()
  expect(channel.url).toContain('/ws/channels/new-pipe?')
  const close = vi.spyOn(channel, 'close')
  channel.readyState = 1
  channel.emit('open')
  await fake.settle()
  expect(close).toHaveBeenCalledWith(1011, expect.any(String))
})

it('releases both forwarded ends when a held invocation is refused without being sent', async () => {
  vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open(supported)
  const function_id = 'orders::stream'
  sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  const binding = { wsBase: 'ws://function-policy.test' }
  const source = inputFromRef({ direction: 'read', channel_id: 'read-end', access_key: 'r' }, binding)
  const sink = outputFromRef({ direction: 'write', channel_id: 'write-end', access_key: 'w' }, binding)
  const result = expect(sdk.call({ function_id, payload: { source, sink } })).rejects.toMatchObject({
    code: 'FUNCTION_NAMESPACE_CONFLICT',
  })
  await fake.settle()
  expect(fake.lastSocket()).toBe(socket)
  refuse(socket, function_id, 'FUNCTION_NAMESPACE_CONFLICT')
  await result
  expect(calls(socket)).toEqual([])
  const [reader, writer] = fake.sockets().slice(-2)
  expect(reader.url).toContain('/ws/channels/read-end?')
  expect(writer.url).toContain('/ws/channels/write-end?')
  const readerClose = vi.spyOn(reader, 'close')
  const writerClose = vi.spyOn(writer, 'close')
  for (const end of [reader, writer]) {
    end.readyState = 1
    end.emit('open')
  }
  await fake.settle()
  expect(readerClose).toHaveBeenCalledWith(1000, 'channel_close')
  expect(writerClose).toHaveBeenCalledWith(1011, expect.any(String))
})

it('waits for a tracked void write callback, fails without replay, and leaves ordinary void unchanged', async () => {
  fake.fakeClock()
  vi.spyOn(console, 'error').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open(supported)
  const function_id = 'orders::bounded'
  sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  const callbacks: Array<(error?: Error | null) => void> = []
  vi.spyOn(socket, 'send').mockImplementation((data, cb) => {
    socket.sent.push(String(data))
    if (cb) callbacks.push(cb)
  })
  const action = CallAction.Void()
  const error = new Error('write failed')
  const done = vi.fn()
  const call = sdk.call({ function_id, payload: null, action }).finally(done)
  const result = expect(call).rejects.toBe(error)
  await expect(sdk.call({ function_id: 'orders::ordinary', payload: null, action })).resolves.toBeUndefined()
  socket.accept(function_id)
  expect(calls(socket)).toHaveLength(2)
  expect(calls(socket)[1]).not.toHaveProperty('invocation_id')
  await fake.settle()
  expect(done).not.toHaveBeenCalled()
  callbacks[1](error)
  await result
  callbacks[0](error)
  socket.drop()
  await fake.elapse(30)
  const next = fake.lastSocket()
  next.open(supported)
  next.accept(function_id)
  expect(calls(next)).toEqual([])
})

it.each(['success', 'failed fragment'])('tracks every fragment of a void write: %s', async (outcome) => {
  vi.spyOn(console, 'error').mockImplementation(() => undefined)
  const { sdk, socket } = worker()
  socket.open(supported)
  const function_id = 'orders::bounded'
  sdk.registerFunction(function_id, handler, { bound: 'read-only' })
  socket.accept(function_id)
  const callbacks: Array<(error?: Error) => void> = []
  const writes = vi.fn((_data: Buffer, _options: { fin?: boolean }, callback: (error?: Error) => void) => {
    callbacks.push(callback)
  })
  vi.spyOn(socket, 'send').mockImplementation(writes as unknown as FakeSocket['send'])
  const done = vi.fn()
  const call = sdk.call({ function_id, payload: 'x'.repeat(16 * 1024 * 1024), action: CallAction.Void() }).finally(done)
  const error = new Error('fragment failed')
  const result = outcome === 'success' ? expect(call).resolves.toBeUndefined() : expect(call).rejects.toBe(error)
  expect(callbacks.length).toBeGreaterThan(1)
  expect(writes.mock.lastCall?.[1]).toMatchObject({ fin: true })
  callbacks.pop()?.() // Completing the final fragment alone is not enough.
  await fake.settle()
  expect(done).not.toHaveBeenCalled()
  if (outcome !== 'success') callbacks.shift()?.(error)
  for (const callback of callbacks) callback()
  await result
})

it('dispatches only the accepted effective publication from the shared fixture', async () => {
  const { sdk, socket } = worker()
  socket.open(supported)
  const { submitted_id, effective_id, register_a, register_b, accepted_b, rejected_a, deliveries_after_b } = publication
  const [delayed, current, missing] = deliveries_after_b.map(({ frame }) => frame)
  const options = { bound: register_a.bound }
  const a = vi.fn(() => 'A')
  const b = vi.fn(() => 'B')
  const deliver = vi.fn((call: { output?: unknown }) => call.output)
  const uuid = vi.spyOn(crypto, 'randomUUID')
  uuid.mockReturnValueOnce(register_a.publication_id as ReturnType<typeof crypto.randomUUID>)
  const old = sdk.registerFunction(submitted_id, a, options)
  expect(regs(socket)[0]).toEqual(register_a)
  socket.deliver({ ...accepted_b, publication_id: register_a.publication_id })
  // The engine admitted this A frame. Hold it outside the receiver until B is current.
  old.unregister()
  uuid.mockReturnValueOnce(register_b.publication_id as ReturnType<typeof crypto.randomUUID>)
  sdk.registerFunction(submitted_id, b, options).onObservationDeliver(deliver)
  expect(regs(socket)[1]).toEqual(register_b)
  const self = sdk.call({ function_id: submitted_id, payload: 'self', action: CallAction.Void() })
  socket.deliver({ ...accepted_b, namespace: 'other' })
  socket.deliver({ ...accepted_b, publication_id: register_a.publication_id })
  socket.deliver(current)
  expect(fake.resultOf(socket, current.invocation_id)?.error).toMatchObject({ code: 'FX_DENIED' })
  expect(calls(socket)).toEqual([])
  socket.deliver(accepted_b)
  await self
  expect(calls(socket)).toMatchObject([{ function_id: effective_id }])
  expect(calls(socket)[0]).not.toHaveProperty('publication_id')
  socket.deliver(rejected_a)
  socket.deliver(delayed)
  socket.deliver(missing)
  const invalid = [{ function_id: submitted_id }, { function_id: `other::${submitted_id}` }, { namespace: 'other' }, { publication_id: null }]
  for (const [index, override] of invalid.entries()) {
    const id = `invalid-${index}`
    socket.deliver({ ...current, ...override, invocation_id: id })
    expect(fake.resultOf(socket, id)?.error).toMatchObject({ code: 'FX_DENIED' })
  }
  const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  const replies = socket.framesOf('invocationresult').length
  socket.deliver({ ...delayed, invocation_id: undefined })
  expect(warn).toHaveBeenCalledWith(expect.stringContaining('FX_DENIED'))
  expect(socket.framesOf('invocationresult')).toHaveLength(replies)
  for (const frame of [delayed, missing]) expect(fake.resultOf(socket, frame.invocation_id)?.error).toMatchObject({ code: 'FX_DENIED' })
  expect(a).not.toHaveBeenCalled()
  expect(b).not.toHaveBeenCalled()
  expect(deliver).not.toHaveBeenCalled()
  socket.clear()
  socket.deliver(current)
  await fake.settle()
  expect(fake.resultOf(socket, current.invocation_id)?.result).toBe('B')
  expect(b).toHaveBeenCalledOnce()
  expect(deliver).toHaveBeenCalledOnce()
  socket.deliver({ ...rejected_a, publication_id: register_b.publication_id })
  socket.deliver({ ...current, invocation_id: 'revoked' })
  expect(fake.resultOf(socket, 'revoked')?.error).toMatchObject({ code: 'FX_DENIED' })
  expect(b).toHaveBeenCalledOnce()
})

it('orders a queued ordinary replacement call after its own registration without holding unrelated ids', async () => {
  const { sdk, socket } = worker()
  const { submitted_id, effective_id, ordinary_delivery } = publication
  socket.open(supported)
  const old = sdk.registerFunction(submitted_id, handler, { bound: 'read-only' })
  const previous = socket.publicationId(submitted_id)
  old.unregister()
  sdk.registerFunction(submitted_id, handler)
  const ordinary = vi.fn(() => 12)
  sdk.registerFunction(ordinary_delivery.function_id, ordinary)
  const held = sdk.call({ function_id: submitted_id, payload: 'new', action: CallAction.Void() })
  socket.deliver({ ...publication.accepted_b, publication_id: previous })
  expect(calls(socket)).toEqual([])
  socket.deliver(ordinary_delivery)
  await fake.settle()
  expect(fake.resultOf(socket, ordinary_delivery.invocation_id)?.result).toBe(12)
  socket.deliver({ ...publication.accepted_b, publication_id: socket.publicationId(submitted_id) })
  await held
  expect(socket.frames().filter((frame) => frame.id === submitted_id || frame.function_id === effective_id)).toMatchObject([
    { type: 'registerfunction', id: submitted_id, bound: 'read-only' },
    { type: 'unregisterfunction', id: submitted_id },
    { type: 'registerfunction', id: submitted_id },
    { type: 'invokefunction', function_id: effective_id },
  ])
})

it('refuses restricted delivery from a context-only peer but preserves ordinary unmarked frames', async () => {
  const { sdk, socket } = worker()
  socket.open([...fake.ENGINE_FEATURES, CONTEXT, POLICY])
  const ordinary = vi.fn(() => 7)
  const { ordinary_delivery } = publication
  sdk.registerFunction(ordinary_delivery.function_id, ordinary)
  expect(regs(socket)[0]).toEqual({ type: 'registerfunction', id: ordinary_delivery.function_id })
  socket.deliver({ ...ordinary_delivery, fx_context: 'restricted', invocation_id: 'refused' })
  socket.deliver({ ...ordinary_delivery, publication_id: 42, invocation_id: 'malformed' })
  expect(ordinary).not.toHaveBeenCalled()
  for (const id of ['refused', 'malformed']) expect(fake.resultOf(socket, id)?.error).toMatchObject({ code: 'FX_DENIED' })
  socket.deliver(ordinary_delivery)
  await fake.settle()
  expect(fake.resultOf(socket, ordinary_delivery.invocation_id)?.result).toBe(7)
})
