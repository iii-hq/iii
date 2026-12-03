import { afterEach, describe, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'

/**
 * `currentClient` gives the client of the place where the caller runs: the
 * client of the handler, or the only client of the process.
 */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { currentClient, registerWorker } = await import('../src/index')

const options = { otel: { enabled: false }, enableMetricsReporting: false }
const made: IIIClient[] = []

/** A worker on its own engine, with one function that answers which client is the current one. */
function worker(name: string): { client: IIIClient; ask: (invocationId: string) => Promise<unknown> } {
  const client = registerWorker(`ws://${name}.test`, options)
  made.push(client)
  const socket = fake.lastSocket()
  let answer: IIIClient | undefined
  client.registerFunction(`${name}::where`, async () => {
    // After an `await`, the handler is still in its invocation.
    await Promise.resolve()
    answer = currentClient()
    return null
  })
  socket.open()
  return {
    client,
    ask: async (invocationId) => {
      socket.deliver({ type: 'invokefunction', invocation_id: invocationId, function_id: `${name}::where`, data: null })
      await fake.settle()
      return answer
    },
  }
}

afterEach(async () => {
  await Promise.all(made.splice(0).map((client) => client.shutdown()))
})

describe('currentClient', () => {
  it('has no client before registerWorker', () => {
    expect(() => currentClient()).toThrow('this process has no iii client')
  })

  it('is the only client of the process, out of a handler', () => {
    const { client } = worker('one')
    expect(currentClient()).toBe(client)
  })

  it('does not pick one of two clients, out of a handler', () => {
    worker('first')
    worker('second')
    expect(() => currentClient()).toThrow('this process has 2 iii clients and no handler runs here')
  })

  it('is the client that runs the handler, also with two clients in the process', async () => {
    const first = worker('first')
    const second = worker('second')
    expect(await first.ask('i-1')).toBe(first.client)
    expect(await second.ask('i-2')).toBe(second.client)
  })

  it('leaves out a client that shut down', async () => {
    const { client: kept } = worker('kept')
    const { client: gone } = worker('gone')
    await gone.shutdown()
    expect(currentClient()).toBe(kept)
  })
})
