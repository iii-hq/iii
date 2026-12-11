import { EventEmitter } from 'node:events'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

/** The cases that every SDK runs (`sdk/fixtures/fx/iii-fx-cases.json`). */
const CASES = resolve(__dirname, '../../../../fixtures/fx/iii-fx-cases.json')

type Case = {
  name: string
  env?: string
  expect: { fx?: Record<string, unknown> | null; error?: string }
}

const { cases } = JSON.parse(readFileSync(CASES, 'utf8')) as { cases: Case[] }

// Inline mock for the 'ws' module, following connection-reattach.test.ts: it
// keeps the frames that the SDK sends.
const sockets: MockWebSocket[] = []

class MockWebSocket extends EventEmitter {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3

  readyState: number = MockWebSocket.CONNECTING
  readonly sent: Array<Buffer | string> = []
  terminated = false

  constructor() {
    super()
    sockets.push(this)
  }

  send(data: Buffer | string, callback?: (err?: Error | null) => void): void {
    this.sent.push(data)
    callback?.()
  }

  ping(): void {}

  close(): void {
    this.readyState = MockWebSocket.CLOSED
  }

  terminate(): void {
    if (this.terminated) return
    this.terminated = true
    this.readyState = MockWebSocket.CLOSED
    this.emit('close')
  }

  simulateOpen(): void {
    this.readyState = MockWebSocket.OPEN
    this.emit('open')
  }

  registerData(): Record<string, unknown> {
    const frame = this.sent
      .map((s) => JSON.parse(s.toString()) as Record<string, unknown>)
      .find((m) => m.function_id === 'engine::workers::register')
    expect(frame).toBeDefined()
    return frame?.data as Record<string, unknown>
  }
}

vi.mock('ws', () => ({
  WebSocket: MockWebSocket,
  default: { WebSocket: MockWebSocket },
}))

vi.resetModules()
const { registerWorker } = await import('../src/index')
const { parseFxEnv } = await import('../src/fx-env')

const makeWorker = () =>
  registerWorker('ws://fx.test', {
    otel: { enabled: false },
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
  })

describe('III_FX (shared cases)', () => {
  it('has the cases', () => {
    expect(cases.length).toBeGreaterThanOrEqual(20)
  })

  it.each(cases.map((c) => [c.name, c] as const))('%s', (_name, c) => {
    if (c.expect.error !== undefined) {
      expect(() => parseFxEnv(c.env)).toThrow(c.expect.error)
    } else {
      expect(parseFxEnv(c.env) ?? null).toEqual(c.expect.fx)
    }
  })
})

describe('III_FX in engine::workers::register', () => {
  beforeEach(() => {
    sockets.length = 0
    vi.stubEnv('III_NAMESPACE', '')
  })

  afterEach(() => {
    vi.unstubAllEnvs()
    vi.useRealTimers()
  })

  it('sends fx beside isolation, read once at the start', async () => {
    vi.useFakeTimers()
    vi.stubEnv('III_FX', '{"ceiling":"self-declared"}')
    const sdk = makeWorker()
    try {
      sockets[0].simulateOpen()
      expect(sockets[0].registerData()).toMatchObject({ isolation: null, fx: { ceiling: 'self-declared' } })

      // A change after the start does not count: the next connection sends the same fx.
      vi.stubEnv('III_FX', '{"ceiling":"confirmed"}')
      sockets[0].terminate()
      await vi.advanceTimersByTimeAsync(50)
      sockets[1].simulateOpen()
      expect(sockets[1].registerData().fx).toEqual({ ceiling: 'self-declared' })
    } finally {
      await sdk.shutdown()
    }
  })

  it('sends no fx key when III_FX is not set', async () => {
    vi.stubEnv('III_FX', undefined)
    const sdk = makeWorker()
    try {
      sockets[0].simulateOpen()
      expect(sockets[0].registerData()).not.toHaveProperty('fx')
    } finally {
      await sdk.shutdown()
    }
  })

  it('stops at the start on a bad III_FX, and opens no socket', () => {
    vi.stubEnv('III_FX', '{"ceiling":"confirmed","tiers":{}}')
    expect(() => makeWorker()).toThrow('III_FX has an unknown key "tiers"')
    expect(sockets).toHaveLength(0)
  })
})
