import type { HttpRequest, HttpResponse } from '@iii-dev/helpers/http'
import { context, propagation, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { afterAll, beforeAll, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'
import { engineHttpUrl, engineWsUrl, execute, uniqueWorkerName } from './utils'

// The setup's worker has a tracer. A fresh SDK copy has none.
vi.resetModules()
const { registerWorker } = await import('../src/index')

const first = { traceId: '4bf92f3577b34da6a3ce929d0e0e4736', flags: '01' }
const second = { traceId: '0af7651916cd43dd8448eb211c80319c', flags: '00' }

let relay: IIIClient
let target: IIIClient

beforeAll(() => {
  propagation.disable()
  context.disable()
  context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
  const options = { otel: { enabled: false }, enableMetricsReporting: false }
  relay = registerWorker(engineWsUrl, { ...options, workerName: uniqueWorkerName('trace-relay') })
  target = registerWorker(engineWsUrl, { ...options, workerName: uniqueWorkerName('trace-target') })
})

afterAll(async () => {
  await Promise.all([relay.shutdown(), target.shutdown()])
  context.disable()
})

it('continues overlapping app traces through the engine to a second worker', async () => {
  let firstEntered!: () => void
  const firstRunning = new Promise<void>((resolve) => {
    firstEntered = resolve
  })
  let secondAnswered!: () => void
  const secondDone = new Promise<void>((resolve) => {
    secondAnswered = resolve
  })
  target.registerFunction('test::trace::target', async (name: string) => {
    await Promise.resolve()
    const parent = trace.getSpanContext(context.active())
    return { name, traceId: parent?.traceId, sampled: parent?.traceFlags }
  })
  const submit = relay.registerFunction('test::trace::submit', async (req: HttpRequest): Promise<HttpResponse> => {
    const { name } = req.body as { name: string }
    if (name === 'first') {
      firstEntered()
      await secondDone
    }
    return { status_code: 200, body: await relay.call({ function_id: 'test::trace::target', payload: name }) }
  })
  const route = relay.observe(
    { function_id: 'http::on-request', args: { method: 'POST', path: '/test/trace' } },
    submit.id,
  )
  await route.ready()
  // The target registers on its own connection.
  await execute(() => relay.call({ function_id: 'test::trace::target', payload: 'ready' }))

  const send = async (name: string, { traceId, flags }: typeof first) => {
    const response = await fetch(`${engineHttpUrl}/test/trace`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', traceparent: `00-${traceId}-00f067aa0ba902b7-${flags}` },
      body: JSON.stringify({ name }),
    })
    return response.json()
  }
  const slow = send('first', first)
  await firstRunning
  const fast = await send('second', second)
  secondAnswered()

  expect(fast).toEqual({ name: 'second', traceId: second.traceId, sampled: 0 })
  expect(await slow).toEqual({ name: 'first', traceId: first.traceId, sampled: 1 })
})
