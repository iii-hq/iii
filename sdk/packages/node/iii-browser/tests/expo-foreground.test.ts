import { afterEach, expect, it, vi } from 'vitest'
import { foregroundWorker } from '../examples/expo/foreground'
import { type ISdk, registerWorker } from '../src/index'
import { elapse, fakeClock, lastSocket, settle, sockets } from './observe-fake-engine'

function lifecycle(currentState: string | null = 'active') {
  let notify: (state: string) => void
  const remove = vi.fn()
  const state = {
    currentState,
    addEventListener(_event: 'change', listener: (state: string) => void) {
      notify = listener
      return { remove }
    },
  }
  return { state, change: (next: string) => notify(next), remove }
}

const connect = () =>
  registerWorker('wss://example.test', { reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 } })
afterEach(() => vi.useRealTimers())

it('replays registrations on network loss, but starts a new worker only after backgrounding', async () => {
  fakeClock()
  const app = lifecycle(null)
  const signals: AbortSignal[] = []
  const stop = foregroundWorker(app.state, connect, (worker, signal) => {
    signals.push(signal)
    worker.registerFunction('mobile::refresh', () => worker.call({ function_id: 'reports::latest', payload: {} }))
    const observer = worker.observe('reports::published', 'mobile::refresh')
    signal.addEventListener('abort', () => void observer.dispose())
  })
  expect(sockets()).toHaveLength(0)
  app.change('active')
  app.change('inactive')
  app.change('active')
  expect(sockets()).toHaveLength(1)
  const first = lastSocket()
  first.open()
  const observation = first.framesOf('observe')[0]
  expect(observation).toMatchObject({ target: { function_id: 'mobile::refresh' } })
  first.deliver({ type: 'observeresult', id: observation.id, state: 'active' })

  const traceparent = '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01'
  first.deliver({
    type: 'invokefunction',
    function_id: 'mobile::refresh',
    invocation_id: 'callback',
    data: {},
    traceparent,
  })
  await settle()
  const call = first.framesOf('invokefunction').find((frame) => frame.function_id === 'reports::latest')
  expect(call?.traceparent).toBe(traceparent)
  first.deliver({ type: 'invocationresult', invocation_id: call?.invocation_id, result: { version: 2 } })
  await settle()
  expect(first.framesOf('invocationresult')).toContainEqual(
    expect.objectContaining({ invocation_id: 'callback', result: { version: 2 } }),
  )

  first.drop()
  await elapse(11)
  const retry = lastSocket()
  retry.open()
  expect(retry.framesOf('reattach')).toHaveLength(1)
  expect(retry.framesOf('registerfunction')).toHaveLength(1)
  expect(retry.framesOf('observe')).toEqual([observation])
  retry.drop()
  app.change('background')
  expect(signals[0].aborted).toBe(true)
  await elapse(1000)
  expect(sockets()).toHaveLength(2)

  app.change('active')
  const resumed = lastSocket()
  resumed.open()
  expect(resumed.framesOf('reattach')).toHaveLength(0)
  expect(resumed.framesOf('registerfunction')).toHaveLength(1)
  expect(resumed.framesOf('observe')).toHaveLength(1)
  expect(resumed.framesOf('observe')[0].id).not.toBe(observation.id)
  stop()
  app.change('active')
  expect(sockets()).toHaveLength(3)
  expect(resumed.framesOf('unobserve')).toHaveLength(1)
  expect(signals[1].aborted).toBe(true)
  expect(app.remove).toHaveBeenCalledOnce()
})

it('cancels a pending read and aborts its writer independently of worker shutdown', async () => {
  const app = lifecycle()
  let sdk!: ISdk
  let session!: AbortSignal
  const stop = foregroundWorker(app.state, connect, (worker, signal) => {
    sdk = worker
    session = signal
  })
  const control = lastSocket()
  control.open()
  const pipe = sdk.pipe()
  const create = control.framesOf('invokefunction').find((frame) => frame.function_id === 'engine::channels::create')
  const ref = { channel_id: 'channel', access_key: 'sample' }
  control.deliver({
    type: 'invocationresult',
    invocation_id: create?.invocation_id,
    result: { reader: { ...ref, direction: 'read' }, writer: { ...ref, direction: 'write' } },
  })
  const { input, output } = await pipe
  session.addEventListener('abort', () => {
    void input.cancel()
    void output.abort('background')
  })
  const read = input.bytes()
  await settle()
  const reader = lastSocket()
  reader.simulateOpen()
  const write = output.write('hello')
  await settle()
  const writer = lastSocket()
  writer.simulateOpen()
  await write
  const call = sdk.call({ function_id: 'reports::latest', payload: {} })
  app.change('background')
  await expect(call).rejects.toThrow(/shutting down/)
  await expect(read).rejects.toMatchObject({ code: 'STREAM_CLOSED' })
  await settle()
  expect(control.readyState).toBe(WebSocket.CLOSED)
  expect(reader.closeCode).toBe(1000)
  expect(writer.closeCode).toBe(4011)
  writer.simulateClose(4011)
  stop()
})

it('closes the connecting worker if setup fails', () => {
  const app = lifecycle()
  expect(() =>
    foregroundWorker(app.state, connect, () => {
      throw new Error('setup failed')
    }),
  ).toThrow('setup failed')
  expect(lastSocket().readyState).toBe(WebSocket.CLOSED)
})
