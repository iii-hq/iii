import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, expect, it, vi } from 'vitest'
import type { FxFunctionBound, IIIClient, PayloadFunctionRef } from '../src/index'
import type { FakeSocket } from './observe-fake-engine'

vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
// The default CI setup imports the real SDK before this suite installs its socket mock.
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { CallAction, callFunctionRef, fn, functionRefSchema, payloadFunctionRef, registerWorker } = await import(
  '../src/index'
)

const POLICY = 'fx.function-policy.v1'
const CONTEXT = 'fx.context.v1'
const supported = [...fake.ENGINE_FEATURES, CONTEXT, POLICY]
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
  expect(ids(socket)).toEqual(['orders::ordinary'])
  expect(regs(socket)[0]).not.toHaveProperty('bound')
  acknowledge(socket, supported)
  const snapshot = regs(socket)[1]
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
  expect(ids(older)).toEqual(['orders::ordinary'])
  acknowledge(older, [...fake.ENGINE_FEATURES, CONTEXT])
  // Changing hooks goes through another registration path and must not bypass the gate.
  ref.onObservationMatch(() => true).onObservationMatch(null)
  expect(ids(older)).toEqual(['orders::ordinary'])
  expect(warn).toHaveBeenCalledWith(expect.stringContaining(POLICY))

  older.drop()
  await fake.elapse(30)
  const upgraded = fake.lastSocket()
  upgraded.open(null)
  expect(ids(upgraded)).toEqual(['orders::ordinary'])
  acknowledge(upgraded, supported)
  expect(regs(upgraded)).toEqual([regs(socket)[0], snapshot])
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
  socket.open([POLICY, CONTEXT, 'observe.v1'])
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
  expect(regs(socket)).toEqual([
    expect.objectContaining({ id: 'orders::override', request_format: plain, response_format: plain }),
  ])
  acknowledge(socket, supported)
  expect(regs(socket)[1]).toMatchObject({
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
    owner_worker_id: '',
  })
  expect(sdk.getConnectionState()).toBe('connected')
  sdk.registerFunction('orders::still-ready', () => 'ready')
  socket.deliver(fake.invokeFunction('orders::unassigned', null, { invocation_id: 'refused' }))
  socket.deliver(fake.invokeFunction('orders::still-ready', null, { invocation_id: 'ordinary' }))
  await fake.settle()
  expect(unresolved).not.toHaveBeenCalled()
  expect(fake.resultOf(socket, 'refused')?.error).toMatchObject({ code: 'function_not_found' })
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
  socket.deliver(fake.functionRegistered('orders::source'))
  socket.deliver(fake.functionRegistered('orders::target'))
  await sdk.call({ function_id: 'orders::source', payload, action: CallAction.Void() })
  expect(calls(socket)).toEqual([expect.objectContaining({ function_id: 'orders::source', data: payload })])
  socket.clear()
  socket.deliver({ ...fake.invokeFunction('orders::source', payload, { invocation_id: 'live' }), fx_context: 'scoped' })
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

it('holds owned policy calls made before and after open, then sends them in order after WorkerRegistered', async () => {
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
  expect(calls(socket)).toMatchObject([{ function_id: 'orders::ordinary' }, { function_id, namespace: 'elsewhere' }])

  socket.clear()
  acknowledge(socket, supported)
  // No FunctionRegistered acknowledgement is needed, and no handler ran locally.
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
  expect(calls(socket)[1]).not.toHaveProperty('invocation_id')
  expect(target).not.toHaveBeenCalled()
  const [direct, , enqueue] = calls(socket)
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
