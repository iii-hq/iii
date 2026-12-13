import { Readable } from 'node:stream'
import { afterEach, describe, expect, it, vi } from 'vitest'
import errorCases from '../../../../fixtures/fx/error-details-cases.json'
import fxCases from '../../../../fixtures/fx/invocation-context-cases.json'
import type { IIIClient } from '../src/types'

// Only tracing is synthetic; the SDK still builds and sends every frame via the fake socket.
const injectTraceparent = vi.hoisted(() => vi.fn<() => string | undefined>())
vi.mock('@iii-dev/helpers/observability', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@iii-dev/helpers/observability')>()),
  injectTraceparent,
}))
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { registerWorker, CallAction } = await import('../src/index')
const { InvocationError } = await import('../src/errors')
const { functionRegistered, settle } = fake

let sdk: IIIClient | undefined
afterEach(async () => {
  injectTraceparent.mockReset()
  vi.useRealTimers()
  await sdk?.shutdown()
  sdk = undefined
})

function worker() {
  sdk = registerWorker('ws://fx.test', {
    otel: { enabled: false },
    enableMetricsReporting: false,
    workerName: 'billing',
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
  })
  return { sdk, socket: fake.lastSocket() }
}

const invokes = (socket: ReturnType<typeof fake.lastSocket>) =>
  socket.framesOf('invokefunction').filter((f) => f.function_id !== 'engine::workers::register')

describe('negotiated FX invocation frames', () => {
  const [, a, b] = fxCases.deliveries.map(({ frame }) => frame)
  it.each(['handler', 'hook', 'unrestricted'])('prepares a stream returned by %s', async (kind) => {
    const { sdk, socket } = worker()
    const frame = kind === 'unrestricted' ? fxCases.deliveries[0].frame : a
    let release!: () => void
    const gate = new Promise<void>((resolve) => { release = resolve })
    let detached!: Promise<unknown>
    const stream = () => {
      if (kind !== 'unrestricted') detached = gate.then(() => sdk.call({ function_id: 'remote::late', payload: {} }))
      return Readable.from(['ok'])
    }
    const ref = sdk.registerFunction(frame.function_id, () => kind === 'hook' ? null : stream())
    if (kind === 'hook') ref.onObservationDeliver(stream)
    socket.open(features)
    socket.deliver(frame)
    await settle()
    const [pipe] = invokes(socket)
    expect(pipe.function_id).toBe('engine::channels::create')
    if (kind === 'unrestricted') expect(pipe).not.toHaveProperty('fx_context')
    else {
      expect(pipe.fx_context).toBe(a.fx_context)
      release()
      await expect(detached).rejects.toThrow('Restricted invocation context')
    }
    const reader = { channel_id: 'c', access_key: 'r', direction: 'read' }
    socket.deliver({ type: 'invocationresult', invocation_id: pipe.invocation_id, result: {
      reader, writer: { ...reader, access_key: 'w', direction: 'write' },
    } })
    await settle()
    const [reply] = socket.framesOf('invocationresult')
    expect(reply.result).toEqual(reader)
    expect(reply).not.toHaveProperty('fx_context')
    expect(JSON.stringify(reply)).not.toContain(a.fx_context!)
    expect(invokes(socket)).toHaveLength(1)
  })

  const features = [...fake.ENGINE_FEATURES, fxCases.feature]

  it('keeps interleaved executions of the same handler separate across two local hops', async () => {
    const { sdk, socket } = worker()
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    sdk.registerFunction(a.function_id, async (name: string) => {
      await gate
      return sdk.call({ function_id: 'local::one', payload: name })
    })
    sdk.registerFunction('local::one', (name: string) => sdk.call({ function_id: 'local::two', payload: name }))
    sdk.registerFunction('local::two', (name: string) =>
      sdk.call({
        function_id: 'remote::leaf',
        payload: sdk.currentInvocation(),
        action: name === 'void' ? CallAction.Void() : undefined,
      }),
    )
    socket.open(features)
    expect(socket.framesOf('invokefunction')[0].data).toMatchObject({
      features: expect.arrayContaining([fxCases.feature]),
    })
    for (const id of ['local::one', 'local::two']) socket.deliver(functionRegistered(id))
    socket.deliver({ ...a, data: 'normal' })
    socket.deliver({ ...b, invocation_id: undefined, data: 'void' })
    await settle()
    release()
    await settle()
    const frames = invokes(socket)
    expect(frames).toHaveLength(2)
    for (const frame of frames) {
      const isVoid = !!frame.action
      expect(frame.fx_context).toBe(isVoid ? b.fx_context : a.fx_context)
      expect(frame.caller).toMatchObject({ function_id: 'local::two', parent: { function_id: 'local::one' } })
      expect(frame.data).toMatchObject({ function_id: 'local::two' })
      const { fx_context, ...rest } = frame
      expect(JSON.stringify(rest)).not.toContain(fx_context as string)
      if (isVoid) expect(frame).not.toHaveProperty('invocation_id')
      else {
        expect(frame.invocation_id).toEqual(expect.any(String))
        socket.deliver({ type: 'invocationresult', invocation_id: frame.invocation_id, result: true })
      }
    }
    await settle()
    expect(socket.framesOf('invocationresult')).toEqual([expect.objectContaining({ invocation_id: a.invocation_id })])
    expect(socket.framesOf('invocationresult')[0]).not.toHaveProperty('fx_context')
  })

  it('rejects another client and a detached continuation without sending either call', async () => {
    const first = worker()
    const second = worker()
    try {
      let release!: () => void
      const gate = new Promise<void>((resolve) => {
        release = resolve
      })
      let detached!: Promise<unknown>
      const request = { function_id: 'remote::leaf', payload: {}, action: CallAction.Void() }
      first.sdk.registerFunction(a.function_id, async () => {
        detached = gate.then(() => first.sdk.call(request))
        return second.sdk.call(request)
      })
      first.socket.open(features)
      second.socket.open(features)
      first.socket.deliver(a)
      await settle()
      expect(first.socket.framesOf('invocationresult')[0].error).toMatchObject({
        message: expect.stringContaining('Restricted invocation context'),
      })
      release()
      await expect(detached).rejects.toThrow('Restricted invocation context')
      expect(invokes(first.socket)).toEqual([])
      expect(invokes(second.socket)).toEqual([])
    } finally {
      await first.sdk.shutdown()
    }
  })

  it('rejects a continuation after reconnecting to a capable engine', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    let failure: unknown
    sdk.registerFunction(a.function_id, async () => {
      await gate
      try {
        await sdk.call({ function_id: 'remote::leaf', payload: {}, action: CallAction.Void() })
      } catch (error) {
        failure = error
      }
    })
    socket.open(features)
    socket.deliver(a)
    await settle()
    socket.drop()
    await fake.elapse(50)
    const replacement = fake.lastSocket()
    expect(replacement).not.toBe(socket)
    replacement.open(features)
    release()
    await settle()
    expect(failure).toMatchObject({ message: expect.stringContaining('Restricted invocation context') })
    expect(invokes(replacement)).toEqual([])
  })

  it.each([undefined, '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01'])(
    'preserves the legacy child envelope with traceparent %s',
    async (traceparent) => {
      injectTraceparent.mockReturnValue(traceparent)
      const { sdk, socket } = worker()
      const { frame } = fxCases.deliveries[0]
      sdk.registerFunction(frame.function_id, () =>
        sdk.call({ function_id: 'remote::leaf', payload: undefined, action: CallAction.Void() }),
      )
      socket.open('legacy')
      socket.deliver(frame)
      await settle()
      expect(invokes(socket)).toStrictEqual([
        {
          type: 'invokefunction',
          function_id: 'remote::leaf',
          action: CallAction.Void(),
          ...(traceparent === undefined ? {} : { traceparent }),
        },
      ])
    },
  )
})

describe('remote invocation failures', () => {
  it.each(errorCases.cases)('$name survives a remote call rethrown by a handler', async ({ error }) => {
    const { sdk, socket } = worker()
    let caught: unknown
    sdk.registerFunction('test::forward', async () => {
      try {
        return await sdk.call({ function_id: 'test::fail', payload: {} })
      } catch (err) {
        caught = err
        throw err
      }
    })
    socket.open()
    socket.deliver({ type: 'invokefunction', invocation_id: 'executor', function_id: 'test::forward', data: {} })
    await settle()
    const [child] = invokes(socket)
    expect(child.caller).toMatchObject({ invocation_id: 'executor' })
    expect(child.invocation_id).toEqual(expect.any(String))
    expect(child.invocation_id).not.toBe('executor')
    socket.deliver({
      type: 'invocationresult',
      invocation_id: child.invocation_id,
      function_id: child.function_id,
      error,
    })
    await settle()
    expect(caught).toBeInstanceOf(InvocationError)
    expect(caught).toMatchObject({ ...error, message: `${error.code}: ${error.message}`, function_id: 'test::fail' })
    if (!('details' in error)) expect(caught).not.toHaveProperty('details')
    const [reply] = socket.framesOf('invocationresult')
    expect(reply.invocation_id).toBe('executor')
    expect(reply.error).toStrictEqual(error)
  })
})

it('isolates overlapping executor contexts, including an id-less void execution', async () => {
  const { sdk, socket } = worker()
  let release!: () => void
  const gate = new Promise<void>((resolve) => {
    release = resolve
  })
  const ids: Record<string, string> = {}
  for (const name of ['normal', 'void']) {
    sdk.registerFunction(`test::${name}`, async () => {
      const context = sdk.currentInvocation()
      if (!context) throw new Error('missing invocation context')
      ids[name] = context.invocation_id
      await gate
      await sdk.call({ function_id: 'test::child', payload: name, action: CallAction.Void() })
    })
  }
  socket.open()
  socket.deliver({ type: 'invokefunction', invocation_id: 'executor', function_id: 'test::normal', data: {} })
  socket.deliver({ type: 'invokefunction', function_id: 'test::void', data: {} })
  await settle()
  expect(ids.normal).toBe('executor')
  expect(ids.void).toEqual(expect.any(String))
  expect(ids.void).not.toBe(ids.normal)
  release()
  await settle()
  const children = invokes(socket)
  expect(children).toHaveLength(2)
  for (const name of ['normal', 'void']) {
    const child = children.find((f) => f.data === name)
    expect(child).toMatchObject({
      action: { type: 'void' },
      caller: { function_id: `test::${name}`, invocation_id: ids[name] },
    })
    expect(child).not.toHaveProperty('invocation_id')
  }
  expect(socket.framesOf('invocationresult')).toMatchObject([{ invocation_id: 'executor' }])
  expect(sdk.currentInvocation()).toBeUndefined()
})
