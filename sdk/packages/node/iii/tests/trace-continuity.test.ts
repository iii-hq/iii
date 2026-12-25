import { context, propagation, ROOT_CONTEXT, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { suppressTracing, W3CTraceContextPropagator } from '@opentelemetry/core'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'

vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { CallAction, registerWorker } = await import('../src/index')

const first = '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01'
const second = '00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00'

let sdk: IIIClient
beforeEach(() => {
  // The suite setup may have installed global OpenTelemetry providers.
  propagation.disable()
  context.disable()
  sdk = registerWorker('ws://trace.test', { otel: { enabled: false }, enableMetricsReporting: false })
})

afterEach(async () => {
  await sdk.shutdown()
  propagation.disable()
  context.disable()
})

it('keeps concurrent app traces separate across awaits and local dispatch without a tracer', async () => {
  const socket = fake.lastSocket()
  let resume!: () => void
  const paused = new Promise<void>((resolve) => {
    resume = resolve
  })
  sdk.registerFunction('orders::submit', async (id: number) => {
    if (id === 1) await paused
    return sdk.call({ function_id: 'orders::notify', payload: id })
  })
  sdk.registerFunction('orders::notify', async (id: number) => {
    await Promise.resolve()
    await sdk.call({ function_id: 'events::send', payload: id, action: CallAction.Void() })
    return null
  })
  socket.open()
  socket.deliver(fake.functionRegistered('orders::notify'))
  socket.clear()
  socket.deliver({ ...fake.invokeFunction('orders::submit', 1, { traceparent: first }), baggage: 'note=private' })
  socket.deliver(fake.invokeFunction('orders::submit', 2, { traceparent: second }))
  await fake.settle()
  resume()
  await fake.settle()
  await sdk.call({ function_id: 'events::send', payload: 3, action: CallAction.Void() })

  const calls = socket.framesOf('invokefunction')
  expect(calls.map(({ data, traceparent }) => [data, traceparent])).toEqual([
    [2, second],
    [1, first],
    [3, undefined],
  ])
  for (const call of calls) {
    expect(call).not.toHaveProperty('baggage')
    expect(call).not.toHaveProperty('metadata')
  }
})

it('uses the incoming parent in an application context manager and prefers an active child', async () => {
  context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
  propagation.setGlobalPropagator(new W3CTraceContextPropagator())
  const socket = fake.lastSocket()
  sdk.registerFunction('orders::submit', async () => {
    await Promise.resolve()
    const parent = trace.getSpanContext(context.active())
    if (!parent) throw new Error('missing parent')
    await context.with(suppressTracing(context.active()), () =>
      sdk.call({ function_id: 'events::quiet', payload: null, action: CallAction.Void() }),
    )
    await context.with(ROOT_CONTEXT, () =>
      sdk.call({ function_id: 'events::independent', payload: null, action: CallAction.Void() }),
    )
    const child = { ...parent, spanId: '1111111111111111', isRemote: false }
    return context.with(trace.setSpanContext(context.active(), child), () =>
      sdk.call({ function_id: 'events::send', payload: null }),
    )
  })
  socket.open()
  socket.clear()
  socket.deliver(fake.invokeFunction('orders::submit', 1, { traceparent: second, invocation_id: 'app' }))
  await fake.settle()
  const [quiet, independent, call] = socket.framesOf('invokefunction')
  expect(quiet).not.toHaveProperty('traceparent')
  expect(independent).not.toHaveProperty('traceparent')
  expect(call.traceparent).toBe(second.replace('b7ad6b7169203331', '1111111111111111'))
  socket.deliver({
    type: 'invocationresult',
    function_id: 'events::send',
    invocation_id: call.invocation_id,
    result: 1,
  })
  await fake.settle()
  expect(fake.resultOf(socket, 'app')).toMatchObject({ result: 1, traceparent: second })
})

it.each([false, true])('keeps two-digit flags with an app W3C propagator installed: %s', async (installed) => {
  context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
  if (installed) propagation.setGlobalPropagator(new W3CTraceContextPropagator())
  const socket = fake.lastSocket()
  sdk.registerFunction('orders::submit', async () => {
    await sdk.call({ function_id: 'events::send', payload: null, action: CallAction.Void() })
    return null
  })
  socket.open()
  socket.clear()
  const prefix = first.slice(0, -2)
  for (const flags of ['10', '11']) {
    socket.deliver(fake.invokeFunction('orders::submit', 1, { traceparent: prefix + flags }))
  }
  await fake.settle()
  const parents = socket.framesOf('invokefunction').map((call) => call.traceparent)
  expect(parents).toEqual((installed ? ['00', '01'] : ['10', '11']).map((flags) => prefix + flags))
})

it('does not forward invalid traceparents or take them from the payload', async () => {
  const socket = fake.lastSocket()
  sdk.registerFunction('orders::submit', async () => {
    await sdk.call({ function_id: 'events::send', payload: null, action: CallAction.Void() })
    return null
  })
  socket.open()
  socket.clear()
  const invalid = [
    undefined,
    `${first}-extra`,
    first.replace('00f067aa0ba902b7', '0000000000000000'),
    first.replace('4bf92f3577b34da6a3ce929d0e0e4736', '00000000000000000000000000000000'),
    'private',
  ]
  for (const traceparent of invalid) {
    socket.deliver(fake.invokeFunction('orders::submit', { traceparent: first }, { traceparent }))
  }
  await fake.settle()
  const calls = socket.framesOf('invokefunction')
  expect(calls).toHaveLength(invalid.length)
  for (const call of calls) expect(call).not.toHaveProperty('traceparent')
})
