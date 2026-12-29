import { execFile } from 'node:child_process'
import { once } from 'node:events'
import type { AddressInfo } from 'node:net'
import { fileURLToPath } from 'node:url'
import { afterEach, beforeEach, expect, it } from 'vitest'
import { WebSocketServer } from 'ws'

// A protocol peer, not an engine. The worker is a process of its own: the
// tests read how it ends.
let server: WebSocketServer
let sent: Record<string, unknown>[]

beforeEach(async () => {
  sent = []
  server = new WebSocketServer({ host: '127.0.0.1', port: 0 })
  await once(server, 'listening')
  server.on('connection', (peer) => {
    const send = (frame: Record<string, unknown>) => peer.send(JSON.stringify(frame))
    peer.on('message', (bytes) => {
      const frame = JSON.parse(bytes.toString()) as Record<string, unknown>
      sent.push(frame)
      if (frame.type !== 'registerfunction') return
      const { id, publication_id } = frame
      send({ type: 'functionregistered', id, namespace: 'default', revision: 0, observers: [], publication_id })
      send({ type: 'invokefunction', function_id: id, data: null, invocation_id: 'i', publication_id, fx_context: 'c' })
      if (id === 'orders::dropped') setTimeout(() => peer.terminate(), 50)
    })
    send({
      type: 'workerregistered',
      worker_id: 'w',
      features: ['observe.v1', 'observe.v2', 'fx.context.v1', 'fx.function-policy.v1', 'fx.publication.v1'],
    })
  })
})

afterEach(async () => {
  for (const peer of server.clients) peer.terminate()
  await new Promise<void>((resolve) => server.close(() => resolve()))
})

/** Runs a worker with one handler, called with limits; its void call comes when the connection or the call is over. */
function run(id: 'orders::returned' | 'orders::dropped', awaited: boolean) {
  const program = `
    import { CallAction, registerWorker } from ${JSON.stringify(new URL('../src/index.ts', import.meta.url).href)}
    const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
    const sdk = registerWorker('ws://127.0.0.1:${(server.address() as AddressInfo).port}', {
      otel: { enabled: false },
      enableMetricsReporting: false,
      reconnectionConfig: { initialDelayMs: 60000 },
    })
    const notify = async () => {
      const call = sdk.call({ function_id: 'orders::notify', payload: null, action: CallAction.Void() })
      if (${awaited}) await call.catch((error) => console.log('rejected: ' + error.message))
      await sleep(200)
      console.log('alive')
      process.exit(0)
    }
    sdk.registerFunction('${id}', async () => {
      if ('${id}' === 'orders::returned') {
        setTimeout(notify, 50)
        return null
      }
      while (sdk.getConnectionState() === 'connected') await sleep(5)
      await notify()
    })
  `
  const env = { ...process.env }
  for (const name of Object.keys(env)) if (name.startsWith('III_')) delete env[name]
  const args = ['--import', 'tsx', '--input-type=module', '--eval', program]
  const cwd = fileURLToPath(new URL('..', import.meta.url))
  return new Promise<{ code: unknown; stdout: string; stderr: string }>((resolve) => {
    execFile(process.execPath, args, { cwd, env, timeout: 20000 }, (error, stdout, stderr) =>
      resolve({ code: error ? error.code : 0, stdout, stderr }),
    )
  })
}

const REASON = 'Restricted invocation context is unavailable on this connection'

it.each([
  'orders::returned',
  'orders::dropped',
] as const)('a void call that nobody awaits is refused and logged, and the process lives on: %s', async (id) => {
  const { code, stdout, stderr } = await run(id, false)
  expect({ code, stderr }).toEqual({ code: 0, stderr: expect.stringContaining(REASON) })
  expect(stdout).toContain('alive')
  expect(stderr).toContain('orders::notify')
  expect(sent.filter((frame) => frame.function_id === 'orders::notify')).toEqual([])
})

it.each([
  'orders::returned',
  'orders::dropped',
] as const)('the same void call rejects for a caller that awaits it: %s', async (id) => {
  const { code, stdout } = await run(id, true)
  expect(stdout).toContain(`rejected: ${REASON}`)
  expect(stdout).toContain('alive')
  expect(code).toBe(0)
  expect(sent.filter((frame) => frame.function_id === 'orders::notify')).toEqual([])
})
