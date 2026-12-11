import { afterEach, describe, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'

/** The error a handler's failure becomes: a thrown InvocationError keeps its code, as in the Go and Rust SDKs. */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { registerWorker } = await import('../src/index')
const { InvocationError, StreamAbortedError } = await import('../src/errors')
const { functionRegistered, invokeFunction, resultOf, settle } = fake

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
  it('answers a routed call with its code, message and own stacktrace', async () => {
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

  it('rejects a local call with the same code and message', async () => {
    const { sdk } = worker()
    const local = await sdk.call({ function_id: 'orders::get', payload: {} }).catch((e) => e)
    expect(local).toBeInstanceOf(InvocationError)
    expect(local).toMatchObject({ code: 'NOT_FOUND', message: 'NOT_FOUND: no order o-9', function_id: 'orders::get' })
    expect(local.stacktrace).toBeUndefined()
  })
})
