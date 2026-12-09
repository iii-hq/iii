import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'
import { bridgeIII } from './bridge-utils'
import type { FakeSocket } from './observe-fake-engine'
import { iii as setupWorker } from './utils'

/**
 * `currentClient`: the client of the handler, else the only client of the
 * process, else an error.
 */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())

// `tests/setup.ts` makes two workers in each test file, and the rule counts
// every client of the process: take them out first.
await setupWorker.shutdown()
await bridgeIII.shutdown()

vi.resetModules()
const fake = await import('./observe-fake-engine')
const sdk = await import('../src/index')

const PUBLISHED = Symbol.for('iii-sdk.current-client')
const options = { otel: { enabled: false }, enableMetricsReporting: false }

type Answer = { client?: IIIClient; error?: string }
type Made = { client: IIIClient; socket: FakeSocket }

function answer(current: () => IIIClient = sdk.currentClient): Answer {
  try {
    return { client: current() }
  } catch (error) {
    return { error: (error as Error).message }
  }
}

/** A client on a fake engine of its own. */
function make(name: string, registerWorker = sdk.registerWorker): Made {
  const client = registerWorker(`ws://${name}.test`, options)
  const socket = fake.lastSocket()
  socket.open()
  return { client, socket }
}

let next = 0

/** Runs `ask` in a handler of `made`, for an invocation from its engine. */
async function inHandler(made: Made, ask: () => Answer = answer): Promise<Answer> {
  const id = String(next++)
  const functionId = `ask::${id}`
  let got: Answer | undefined
  const fn = made.client.registerFunction(functionId, async () => {
    // After an `await`, the handler is still in its invocation.
    await Promise.resolve()
    got = ask()
    return null
  })
  made.socket.deliver(fake.invokeFunction(functionId, null, { invocation_id: `i-${id}` }))
  await fake.settle()
  fn.unregister()
  expect(fake.resultOf(made.socket, `i-${id}`)).toBeDefined()
  return got as Answer
}

type Step =
  | { step: 'make'; client: string }
  | { step: 'shutdown'; client: string }
  | { step: 'ask'; in_handler_of: string | null; expect: { client?: string; error?: string } }

/** The cases that every SDK runs (`sdk/fixtures/fx/current-client-cases.json`). */
const CASES = resolve(__dirname, '../../../../fixtures/fx/current-client-cases.json')
const { cases } = JSON.parse(readFileSync(CASES, 'utf8')) as { cases: { name: string; steps: Step[] }[] }

describe('currentClient (shared cases)', () => {
  it('has the cases', () => {
    expect(cases.length).toBeGreaterThanOrEqual(9)
  })

  it.each(cases.map((c) => [c.name, c] as const))('%s', async (_name, c) => {
    expect(answer().error).toContain('this process has no iii client')
    const made = new Map<string, Made>()
    const gone = new Set<string>()
    const of = (name: string) => made.get(name) as Made
    try {
      for (const step of c.steps) {
        if (step.step === 'make') {
          made.set(step.client, make(step.client))
        } else if (step.step === 'shutdown') {
          await of(step.client).client.shutdown()
          gone.add(step.client)
        } else {
          const got = step.in_handler_of === null ? answer() : await inHandler(of(step.in_handler_of))
          if (step.expect.client !== undefined) {
            expect(got.client).toBe(of(step.expect.client).client)
          } else {
            expect(got.client).toBeUndefined()
            expect(got.error).toContain(step.expect.error)
          }
        }
      }
    } finally {
      for (const [name, m] of made) if (!gone.has(name)) await m.client.shutdown()
    }
  })
})

describe('currentClient', () => {
  // Shut down after each test, also when an assertion fails: a client left
  // over counts in the next test.
  const live: Made[] = []
  const own = (m: Made): Made => {
    live.push(m)
    return m
  }
  /** A shutdown that is a step of the test. */
  const stop = async (m: Made): Promise<void> => {
    live.splice(live.indexOf(m), 1)
    await m.client.shutdown()
  }
  afterEach(async () => {
    for (const m of live.splice(0)) await m.client.shutdown()
  })

  it('is the client of a handler that a local call runs', async () => {
    own(make('a'))
    const b = own(make('b'))
    let got: Answer | undefined
    b.client.registerFunction('b::where', async () => {
      got = answer()
      return null
    })
    b.socket.deliver(fake.functionRegistered('b::where'))
    await fake.settle()
    b.socket.clear()
    await b.client.call({ function_id: 'b::where', payload: {} })
    expect(got?.client).toBe(b.client)
    expect(b.socket.framesOf('invokefunction')).toEqual([])
  })

  it('stays the client of the handler in a timer the handler starts', async () => {
    own(make('a'))
    const b = own(make('b'))
    const got = await inHandler(b, () => answer())
    expect(got.client).toBe(b.client)
    let later: Answer | undefined
    b.client.registerFunction('b::later', async () => {
      await new Promise<void>((done) =>
        setTimeout(() => {
          later = answer()
          done()
        }, 1),
      )
      return null
    })
    b.socket.deliver(fake.invokeFunction('b::later', null, { invocation_id: 'i-later' }))
    await vi.waitFor(() => expect(later).toBeDefined())
    expect(later?.client).toBe(b.client)
  })

  it('is published on globalThis, and a second copy of the SDK reads the same clients', async () => {
    const published = (globalThis as Record<symbol, unknown>)[PUBLISHED] as () => IIIClient
    expect(typeof published).toBe('function')

    vi.resetModules()
    const second = await import('../src/index')
    expect(second.currentClient).not.toBe(sdk.currentClient)
    // `??=`: a later copy keeps the function that is there.
    expect((globalThis as Record<symbol, unknown>)[PUBLISHED]).toBe(published)

    const a = own(make('a'))
    expect(published()).toBe(a.client)
    expect(second.currentClient()).toBe(a.client)

    // A client of the second copy counts for every copy.
    const b = own(make('b', second.registerWorker))
    expect(answer(published).error).toContain('this process has 2 iii clients')
    expect(answer(sdk.currentClient).error).toContain('this process has 2 iii clients')

    // In a handler of the second copy's client, the published function gives it.
    expect((await inHandler(b, () => answer(published))).client).toBe(b.client)
    expect((await inHandler(a, () => answer(second.currentClient))).client).toBe(a.client)

    await stop(a)
    expect(published()).toBe(b.client)
    await stop(b)
    expect(answer(published).error).toContain('this process has no iii client')
  })

  it('leaves no client in the process when registerWorker throws', async () => {
    // The fake socket takes any URL; the real `ws` throws on a bad one.
    vi.doUnmock('ws')
    vi.resetModules()
    try {
      const real = await import('../src/index')
      expect(() => real.registerWorker('not-a-url', options)).toThrow('Invalid URL')
    } finally {
      vi.doMock('ws', async () => (await import('./observe-fake-engine')).wsModule())
    }
    expect(answer().error).toContain('this process has no iii client')
  })
})
