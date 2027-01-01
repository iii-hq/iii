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
const { settle } = fake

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
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    let detached!: Promise<unknown>
    const stream = () => {
      if (kind !== 'unrestricted') detached = gate.then(() => sdk.call({ function_id: 'remote::late', payload: {} }))
      return Readable.from(['ok'])
    }
    const ref = sdk.registerFunction(frame.function_id, () => (kind === 'hook' ? null : stream()))
    if (kind === 'hook') ref.onObservationDeliver(stream)
    openFx(socket)
    socket.deliver(
      kind === 'unrestricted' ? frame : { ...frame, publication_id: socket.publicationId(frame.function_id) },
    )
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
    socket.deliver({
      type: 'invocationresult',
      invocation_id: pipe.invocation_id,
      result: {
        reader,
        writer: { ...reader, access_key: 'w', direction: 'write' },
      },
    })
    await settle()
    const [reply] = socket.framesOf('invocationresult')
    expect(reply.result).toEqual(reader)
    expect(reply).not.toHaveProperty('fx_context')
    expect(JSON.stringify(reply)).not.toContain(a.fx_context!)
    expect(invokes(socket)).toHaveLength(1)
  })

  function openFx(socket: ReturnType<typeof fake.lastSocket>) {
    socket.open([...fake.ENGINE_FEATURES, fxCases.feature, 'fx.publication.v1'])
    for (const frame of socket.framesOf('registerfunction')) socket.accept(String(frame.id))
  }

  it('routes interleaved restricted calls to an ordinary local target but still dispatches unscoped calls locally', async () => {
    const { sdk, socket } = worker()
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    const target = vi.fn((name: string) => name)
    const function_id = 'local::target'
    sdk.registerFunction(a.function_id, async (name: string) => {
      await gate
      return sdk.call({ function_id, payload: name, action: name === 'void' ? CallAction.Void() : undefined })
    })
    sdk.registerFunction(function_id, target)
    openFx(socket)
    expect(socket.framesOf('invokefunction')[0].data).toMatchObject({
      features: expect.arrayContaining([fxCases.feature]),
    })
    await expect(sdk.call({ function_id, payload: 'unscoped' })).resolves.toBe('unscoped')
    expect(target).toHaveBeenCalledOnce()
    expect(invokes(socket)).toEqual([])
    target.mockClear()

    socket.deliver({ ...a, publication_id: socket.publicationId(a.function_id), data: 'normal' })
    socket.deliver({
      ...b,
      publication_id: socket.publicationId(b.function_id),
      invocation_id: undefined,
      data: 'void',
    })
    await settle()
    release()
    await settle()
    expect(target).not.toHaveBeenCalled()
    const frames = invokes(socket)
    expect(frames).toHaveLength(2)
    for (const frame of frames) {
      const isVoid = !!frame.action
      expect(frame).toMatchObject({
        function_id,
        data: isVoid ? 'void' : 'normal',
        fx_context: isVoid ? b.fx_context : a.fx_context,
        caller: { function_id: a.function_id },
      })
      const { fx_context, ...rest } = frame
      expect(JSON.stringify(rest)).not.toContain(fx_context as string)
      if (isVoid) expect(frame).not.toHaveProperty('invocation_id')
      else {
        expect(frame.invocation_id).toEqual(expect.any(String))
        socket.deliver({
          type: 'invocationresult',
          invocation_id: frame.invocation_id,
          error: { code: 'FX_DENIED', message: 'callee exceeds the inherited bound' },
        })
      }
    }
    await settle()
    expect(target).not.toHaveBeenCalled()
    expect(socket.framesOf('invocationresult')).toEqual([
      expect.objectContaining({
        invocation_id: a.invocation_id,
        error: expect.objectContaining({ code: 'FX_DENIED' }),
      }),
    ])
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
      const request = { function_id: 'local::target', payload: {}, action: CallAction.Void() }
      const target = vi.fn(() => null)
      first.sdk.registerFunction(request.function_id, target)
      second.sdk.registerFunction(request.function_id, target)
      first.sdk.registerFunction(a.function_id, async () => {
        detached = gate.then(() => first.sdk.call(request))
        return second.sdk.call(request)
      })
      openFx(first.socket)
      openFx(second.socket)
      first.socket.deliver({ ...a, publication_id: first.socket.publicationId(a.function_id) })
      await settle()
      expect(first.socket.framesOf('invocationresult')[0].error).toMatchObject({
        message: expect.stringContaining('Restricted invocation context'),
      })
      release()
      await expect(detached).rejects.toThrow('Restricted invocation context')
      expect(invokes(first.socket)).toEqual([])
      expect(invokes(second.socket)).toEqual([])
      expect(target).not.toHaveBeenCalled()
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
    openFx(socket)
    socket.deliver({ ...a, publication_id: socket.publicationId(a.function_id) })
    await settle()
    socket.drop()
    await fake.elapse(50)
    const replacement = fake.lastSocket()
    expect(replacement).not.toBe(socket)
    openFx(replacement)
    release()
    await settle()
    expect(failure).toMatchObject({ message: expect.stringContaining('Restricted invocation context') })
    expect(invokes(replacement)).toEqual([])
  })

  it('does not buffer a scoped invocation if its socket closes during serialization', async () => {
    fake.fakeClock()
    const { sdk, socket } = worker()
    let failed: unknown
    const function_id = 'local::target'
    const target = vi.fn(() => null)
    sdk.registerFunction(function_id, target)
    sdk.registerFunction(a.function_id, async () => {
      try {
        await sdk.call({
          function_id,
          payload: {
            toJSON: () => {
              socket.drop()
              return null
            },
          },
          action: CallAction.Void(),
        })
      } catch (error) {
        failed = error
      }
    })
    openFx(socket)
    socket.deliver({ ...a, publication_id: socket.publicationId(a.function_id) })
    await settle()
    expect(failed).toMatchObject({ message: expect.stringContaining('Restricted invocation context') })
    expect(invokes(socket)).toEqual([])
    await fake.elapse(50)
    const replacement = fake.lastSocket()
    openFx(replacement)
    expect(invokes(replacement)).toEqual([])
    expect(target).not.toHaveBeenCalled()
  })

  it.each([
    undefined,
    '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01',
  ])('preserves the legacy child envelope with traceparent %s', async (traceparent) => {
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
  })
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
