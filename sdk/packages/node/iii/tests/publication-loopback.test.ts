import { once } from 'node:events'
import type { AddressInfo } from 'node:net'
import { expect, it } from 'vitest'
import { WebSocketServer } from 'ws'
import fixture from '../../../../fixtures/fx/publication-v1.json'
import { registerWorker } from '../src/iii'
import { functionRefSchema } from '../src/payload-function-ref'

// A protocol peer, not an engine or HTTP service. Exercise real ws serialization and ordering.
it('round-trips a call queued before negotiation through the effective name', async () => {
  const server = new WebSocketServer({ host: '127.0.0.1', port: 0 })
  await once(server, 'listening')
  const calls: Record<string, unknown>[] = []
  const registrations: Record<string, unknown>[] = []
  const { effective_id, submitted_id } = fixture
  server.on('connection', (peer) => {
    const send = (frame: Record<string, unknown>) => peer.send(JSON.stringify(frame))
    peer.on('message', (bytes) => {
      const frame = JSON.parse(bytes.toString()) as Record<string, unknown>
      if (frame.type === 'registerfunction') {
        registrations.push(frame)
        send({ ...fixture.accepted_b, publication_id: frame.publication_id })
      } else if (frame.type === 'invokefunction' && frame.function_id !== 'engine::workers::register') {
        calls.push(frame)
        send({ ...frame, publication_id: registrations[0]?.publication_id })
      } else if (frame.type === 'invocationresult') {
        send(frame)
      }
    })
    send({ type: 'workerregistered', worker_id: 'loopback', features: [fixture.feature, 'fx.function-policy.v1'] })
  })
  const port = (server.address() as AddressInfo).port
  const sdk = registerWorker(`ws://127.0.0.1:${port}`, {
    otel: { enabled: false },
    enableMetricsReporting: false,
    reconnectionConfig: { maxRetries: 0 },
  })
  try {
    sdk.registerFunction(submitted_id, (n: number) => n + 1, { request_format: functionRefSchema() })
    await expect(sdk.call({ function_id: submitted_id, payload: 41, timeoutMs: 2000 })).resolves.toBe(42)
    expect(registrations).toMatchObject([
      { id: submitted_id, publication_id: expect.stringMatching(/^[0-9a-f-]{36}$/) },
    ])
    expect(calls).toMatchObject([{ function_id: effective_id, data: 41 }])
    expect(calls[0]).not.toHaveProperty('publication_id')
  } finally {
    await sdk.shutdown()
    for (const peer of server.clients) peer.terminate()
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
})
