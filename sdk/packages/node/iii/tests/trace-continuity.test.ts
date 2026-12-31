import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { context, propagation, ROOT_CONTEXT, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { suppressTracing, W3CTraceContextPropagator } from '@opentelemetry/core'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'

vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { CallAction, registerWorker } = await import('../src/index')

/** Shared vectors the Node, Python, Rust and Go SDKs run (`sdk/fixtures/trace-context`). */
const vectors: { cases: { note: string; traceparent: string; forward: string | null }[] } = JSON.parse(
  readFileSync(resolve(__dirname, '../../../../fixtures/trace-context/traceparent.json'), 'utf8'),
)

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

it.each([false, true])('forwards the shared vectors, with an app W3C propagator installed: %s', async (installed) => {
  context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
  if (installed) propagation.setGlobalPropagator(new W3CTraceContextPropagator())
  const socket = fake.lastSocket()
  sdk.registerFunction('orders::submit', async (note: string) => {
    await sdk.call({ function_id: 'events::send', payload: note, action: CallAction.Void() })
    return null
  })
  socket.open()
  socket.clear()
  const prefix = first.slice(0, -2)
  const cases = [
    ...vectors.cases,
    { note: 'reserved flag', traceparent: `${prefix}10`, forward: `${prefix}00` },
    { note: 'reserved flag with sampled', traceparent: `${prefix}11`, forward: `${prefix}01` },
  ]
  for (const { note, traceparent } of cases) {
    socket.deliver(fake.invokeFunction('orders::submit', note, { traceparent }))
  }
  await fake.settle()
  // Without a valid parent, an app propagator sends the handler's own synthetic span.
  const forwarded = socket.framesOf('invokefunction').map(({ data, traceparent }) => [data, traceparent ?? null])
  if (!installed) expect(forwarded).toEqual(cases.map(({ note, forward }) => [note, forward]))
  else {
    for (const [i, { note, traceparent, forward }] of cases.entries()) {
      expect(forwarded[i][0]).toBe(note)
      if (forward) expect(forwarded[i][1]).toBe(forward)
      else expect(forwarded[i][1]).not.toContain(traceparent.slice(3, 35))
    }
  }
})

it('does not take a traceparent from the payload', async () => {
  const socket = fake.lastSocket()
  sdk.registerFunction('orders::submit', async () => {
    await sdk.call({ function_id: 'events::send', payload: null, action: CallAction.Void() })
    return null
  })
  socket.open()
  socket.clear()
  socket.deliver(fake.invokeFunction('orders::submit', { traceparent: first }))
  await fake.settle()
  const calls = socket.framesOf('invokefunction')
  expect(calls).toHaveLength(1)
  expect(calls[0]).not.toHaveProperty('traceparent')
})
