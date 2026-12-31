import { afterEach, describe, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'

/** The error a handler's failure becomes: a thrown InvocationError keeps its code, as in the Go and Rust SDKs. */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { registerWorker } = await import('../src/index')
const { InvocationError, StreamAbortedError } = await import('../src/errors')
const { functionRegistered, invokeFunction, observerInfo, resultOf, settle } = fake

let sdk: IIIClient | undefined
afterEach(async () => {
  vi.restoreAllMocks()
  await sdk?.shutdown()
  sdk = undefined
})

function worker() {
  sdk = registerWorker('ws://local.test', {
    otel: { enabled: false },
    enableMetricsReporting: false,
    workerName: 'orders',
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
  } as never)
  const socket = fake.lastSocket()
  sdk.registerFunction('orders::get', async () => {
    throw new InvocationError({ code: 'NOT_FOUND', message: 'no order o-9' })
  })
  sdk.registerFunction('orders::pay', async () => {
    throw new InvocationError({ code: 'CONFLICT', message: 'order o-1 is already paid', stacktrace: 'at pay' })
  })
  sdk.registerFunction('orders::export', async () => {
    throw new StreamAbortedError('disk full')
  })
  sdk.registerFunction('orders::crash', async () => {
    throw new Error('boom')
  })
  sdk.registerFunction('orders::status', async () => {
    // a code the engine could not decode (a number from plain JS)
    throw new InvocationError({ code: 404 as never, message: 'no order o-9' })
  })
  socket.open()
  for (const id of ['orders::get', 'orders::pay', 'orders::export', 'orders::crash', 'orders::status']) {
    socket.deliver(functionRegistered(id))
  }
  return { sdk, socket }
}

describe('a handler that throws an InvocationError', () => {
  it('answers a call from the engine with its code, message and own stacktrace', async () => {
    const { socket } = worker()
    socket.deliver(invokeFunction('orders::get', {}, { invocation_id: 'i-1' }))
    socket.deliver(invokeFunction('orders::pay', {}, { invocation_id: 'i-2' }))
    socket.deliver(invokeFunction('orders::export', {}, { invocation_id: 'i-3' }))
    socket.deliver(invokeFunction('orders::crash', {}, { invocation_id: 'i-4' }))
    socket.deliver(invokeFunction('orders::status', {}, { invocation_id: 'i-5' }))
    await settle()
    expect(resultOf(socket, 'i-1')?.error).toEqual({ code: 'NOT_FOUND', message: 'no order o-9' })
    expect(resultOf(socket, 'i-2')?.error).toEqual({
      code: 'CONFLICT',
      message: 'order o-1 is already paid',
      stacktrace: 'at pay',
    })
    expect(resultOf(socket, 'i-3')?.error).toEqual({ code: 'STREAM_ABORTED', message: 'stream aborted: disk full' })
    // any other error is still invocation_failed, with its stack
    expect(resultOf(socket, 'i-4')?.error).toEqual({
      code: 'invocation_failed',
      message: 'boom',
      stacktrace: expect.stringContaining('Error: boom'),
    })
    // a code that is not a string is not kept
    expect(resultOf(socket, 'i-5')?.error).toMatchObject({ code: 'invocation_failed', message: '404: no order o-9' })
  })

  it('keeps its details only when they are an object', async () => {
    const { sdk, socket } = worker()
    sdk.registerFunction('orders::held', async () => {
      throw new InvocationError({ code: 'CONFLICT', message: 'order o-1 is held', details: { order: 'o-1' } })
    })
    sdk.registerFunction('orders::listed', async () => {
      // details the engine could not decode
      throw new InvocationError({ code: 'CONFLICT', message: 'order o-1 is held', details: ['o-1'] as never })
    })
    socket.deliver(functionRegistered('orders::held'))
    socket.deliver(functionRegistered('orders::listed'))
    await settle()
    const local = await sdk.call({ function_id: 'orders::listed', payload: {} }).catch((e) => e)
    expect(local).toMatchObject({ code: 'CONFLICT', message: 'CONFLICT: order o-1 is held' })
    expect(local.details).toBeUndefined()
    socket.deliver(invokeFunction('orders::held', {}, { invocation_id: 'i-8' }))
    socket.deliver(invokeFunction('orders::listed', {}, { invocation_id: 'i-9' }))
    await settle()
    expect(resultOf(socket, 'i-8')?.error).toEqual({
      code: 'CONFLICT',
      message: 'order o-1 is held',
      details: { order: 'o-1' },
    })
    expect(resultOf(socket, 'i-9')?.error).toEqual({ code: 'CONFLICT', message: 'order o-1 is held' })
    expect(resultOf(socket, 'i-9')?.error).not.toHaveProperty('details')
  })

  it('rejects a local call with the same code and message', async () => {
    const { sdk } = worker()
    const local = await sdk.call({ function_id: 'orders::get', payload: {} }).catch((e) => e)
    expect(local).toBeInstanceOf(InvocationError)
    expect(local).toMatchObject({ code: 'NOT_FOUND', message: 'NOT_FOUND: no order o-9', function_id: 'orders::get' })
    expect(local.stacktrace).toBeUndefined()
  })

  it('answers with the code of a failed call it rethrows', async () => {
    const { sdk, socket } = worker()
    // the failed call's InvocationError is the handler's own rejection
    sdk.registerFunction('orders::lookup', async () => sdk.call({ function_id: 'stock::check', payload: {} }))
    socket.deliver(functionRegistered('orders::lookup'))
    await settle()
    socket.deliver(invokeFunction('orders::lookup', {}, { invocation_id: 'i-6' }))
    await settle()
    const out = socket.framesOf('invokefunction').find((f) => f.function_id === 'stock::check')
    socket.deliver({
      type: 'invocationresult',
      invocation_id: out?.invocation_id,
      function_id: 'stock::check',
      error: { code: 'function_not_found', message: 'no function stock::check' },
    })
    await settle()
    expect(resultOf(socket, 'i-6')?.error).toEqual({ code: 'function_not_found', message: 'no function stock::check' })
  })

  it("shows its code to a deliver hook and its observers' filters", async () => {
    const { sdk, socket } = worker()
    sdk
      .registerFunction('orders::find', async () => {
        throw new InvocationError({ code: 'NOT_FOUND', message: 'no order o-9' })
      })
      .onObservationDeliver(async (call, observers) => ({
        error: call.error,
        matched: observers.filter((obs) => obs.matches(call)).map((obs) => obs.id),
      }))
    socket.deliver(
      functionRegistered('orders::find', [
        observerInfo('missing', 'alerts::missing', {
          capture: ['error'],
          filters: { 'error.code': { $eq: 'NOT_FOUND' } },
        }),
        observerInfo('crashes', 'alerts::crashes', {
          capture: ['error'],
          filters: { 'error.code': { $eq: 'invocation_failed' } },
        }),
      ]),
    )
    await settle()
    const expected = { error: { code: 'NOT_FOUND', message: 'no order o-9' }, matched: ['missing'] }
    // the local path, and a routed call from the engine
    await expect(sdk.call({ function_id: 'orders::find', payload: {} })).resolves.toMatchObject(expected)
    socket.deliver(invokeFunction('orders::find', {}, { invocation_id: 'i-7' }))
    await settle()
    expect(resultOf(socket, 'i-7')).toMatchObject({ result: expected, delivered: true })
  })
})
