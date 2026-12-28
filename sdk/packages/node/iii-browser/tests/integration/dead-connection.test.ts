import { type AddressInfo, connect, createServer, type Server, type Socket } from 'node:net'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { registerWorker } from '../../src/index'
import type { ISdk } from '../../src/types'
import { engineWsUrl, execute, iii, sleep } from './utils'

/** A connection through the line below. Either half can go silent without a close. */
interface Pair {
  client: Socket
  engine: Socket
  toEngine: boolean
  /** `handshake`: the socket opens, and nothing the engine says after that arrives. */
  toClient: boolean | 'handshake'
}

let line: Server
let pairs: Pair[]
/** What the next connections are like. */
let next: Pick<Pair, 'toEngine' | 'toClient'>
let page: EventTarget
let sdk: ISdk | undefined

beforeEach(async () => {
  pairs = []
  next = { toEngine: true, toClient: true }
  const target = new URL(engineWsUrl)
  line = createServer((client) => {
    const engine = connect(Number(target.port), target.hostname)
    const pair: Pair = { client, engine, ...next }
    pairs.push(pair)
    client.on('data', (data) => pair.toEngine && engine.write(data))
    engine.on('data', (data) => {
      if (pair.toClient === true) client.write(data)
      if (pair.toClient !== 'handshake') return
      // The answer to the upgrade ends with an empty line.
      const head = Buffer.from(data as Buffer)
      const end = head.indexOf('\r\n\r\n')
      client.write(end < 0 ? head : head.subarray(0, end + 4))
      if (end >= 0) pair.toClient = false
    })
    // A silent line says nothing of a close either.
    client.on('close', () => pair.toEngine && pair.toClient === true && engine.destroy())
    engine.on('close', () => pair.toClient === true && client.destroy())
    for (const socket of [client, engine]) socket.on('error', () => undefined)
  })
  await new Promise<void>((resolve) => line.listen(0, '127.0.0.1', resolve))
  // What a page has and Node hasn't: the event of a network that is back.
  page = new EventTarget()
  vi.stubGlobal('addEventListener', page.addEventListener.bind(page))
  vi.stubGlobal('removeEventListener', page.removeEventListener.bind(page))
})

afterEach(async () => {
  await sdk?.shutdown()
  for (const { client, engine } of pairs) {
    client.destroy()
    engine.destroy()
  }
  await new Promise((resolve) => line.close(resolve))
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

/** A worker on the line, and how another one reaches its function. */
async function worker() {
  const id = `dead-line-${crypto.randomUUID().slice(0, 8)}`
  const { port } = line.address() as AddressInfo
  sdk = registerWorker(`ws://127.0.0.1:${port}`, {
    workerName: id,
    reconnectionConfig: { initialDelayMs: 200, jitterFactor: 0 },
  })
  sdk.registerFunction(`${id}::water`, async () => 'watered')
  const water = () => iii.call<unknown, string>({ function_id: `${id}::water`, payload: {}, timeoutMs: 1_000 })
  expect(await execute(water)).toBe('watered')
  // Long enough for the engine's first answer to a ping.
  await sleep(1_500)
  return water
}

it('replaces a line that went silent, and the engine finds the worker on the new one', async () => {
  const water = await worker()
  await sleep(1_000)
  expect(pairs).toHaveLength(1)

  Object.assign(pairs[0], { toEngine: false, toClient: false })
  page.dispatchEvent(new Event('online'))
  await vi.waitFor(() => expect(pairs).toHaveLength(2), { timeout: 20_000 })
  expect(await execute(water)).toBe('watered')
})

it('gets its name back when a connection ended before the engine could say who it is', async () => {
  const warned = vi.spyOn(console, 'warn').mockReturnValue(undefined)
  const water = await worker()

  // The new connection opens and tells the engine its name, which holds it from
  // then on. The client hears nothing more, and loses the connection.
  next = { toEngine: true, toClient: 'handshake' }
  pairs[0].client.destroy()
  await vi.waitFor(() => expect(pairs).toHaveLength(2), { timeout: 5_000 })
  await sleep(1_000)
  next = { toEngine: true, toClient: true }
  pairs[1].client.destroy()
  await vi.waitFor(() => expect(warned.mock.calls.flat().join()).toContain('Trying again'), { timeout: 5_000 })
  expect(sdk?.getFatalError()).toBeUndefined()

  // The engine lets go of it.
  pairs[1].engine.destroy()
  expect(await execute(water)).toBe('watered')
})
