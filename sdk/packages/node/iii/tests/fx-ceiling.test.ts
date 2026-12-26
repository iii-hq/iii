import { EventEmitter } from 'node:events'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { FxTier } from '../src/fx'
import type { FxOptions } from '../src/index'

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

// Never touch ~/.iii or create a real socket in these tests.
vi.mock('../src/process-marker', () => ({ announceProcess: () => () => {} }))
vi.resetModules()
const { registerWorker } = await import('../src/index')
const { parseFxEnv } = await import('../src/fx-env')

const makeWorker = (fx?: FxOptions) =>
  registerWorker('ws://fx.test', {
    fx,
    otel: { enabled: false },
    reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
  })

const optionTier = {
  name: 'app.1-default',
  grade: 'proven',
  effects: {
    read: ['orders.v2', 'Any Worker:A Type', 'orders:🐱', 'orders:\uFFFD', 'orders:e\u0301'],
    write: [],
    connects: ['orders:DB.URL-1'],
    io: true,
  },
  unknown: ['legacy::V1::get_by-id'],
} as const satisfies FxTier
const envTier = {
  name: 'managed',
  grade: 'enforced',
  effects: { delete: 'all' },
  unknown: 'all',
} as const satisfies FxTier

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
    vi.stubEnv('III_ISOLATION', '')
  })

  afterEach(() => {
    vi.unstubAllEnvs()
    vi.restoreAllMocks()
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

  it.each([
    { label: 'options only', env: undefined, options: { tiers: [optionTier] }, expected: { tiers: [optionTier] } },
    { label: 'empty env', env: '', options: { tiers: [optionTier] }, expected: { tiers: [optionTier] } },
    {
      label: 'env ceiling and option tiers',
      env: '{"ceiling":"unknown"}',
      options: { tiers: [optionTier] },
      expected: { ceiling: 'unknown', tiers: [optionTier] },
    },
    {
      label: 'env tiers only',
      env: JSON.stringify({ tiers: [envTier] }),
      options: undefined,
      expected: { tiers: [envTier] },
    },
  ])('registers the resolved fx: $label', async ({ env, options, expected }) => {
    vi.stubEnv('III_FX', env)
    const warn = vi.spyOn(console, 'warn')
    const sdk = makeWorker(options)
    try {
      sockets[0].simulateOpen()
      expect(sockets[0].registerData().fx).toEqual(expected)
      expect(warn).not.toHaveBeenCalledWith(expect.stringContaining('III_FX tiers override'))
    } finally {
      await sdk.shutdown()
    }
  })

  it('keeps the env ceiling and tiers and warns once per client, not on reconnect', async () => {
    vi.useFakeTimers()
    const expected = { ceiling: 'confirmed', tiers: [envTier] }
    vi.stubEnv('III_FX', JSON.stringify(expected))
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const sdk = makeWorker({ tiers: [optionTier] })
    try {
      sockets[0].simulateOpen()
      expect(sockets[0].registerData().fx).toEqual(expected)
      sockets[0].terminate()
      await vi.advanceTimersByTimeAsync(50)
      sockets[1].simulateOpen()
      expect(sockets[1].registerData().fx).toEqual(expected)
      expect(warn.mock.calls.filter(([message]) => String(message).includes('III_FX tiers override'))).toHaveLength(1)

      const other = makeWorker({ tiers: [optionTier] })
      try {
        expect(warn.mock.calls.filter(([message]) => String(message).includes('III_FX tiers override'))).toHaveLength(2)
      } finally {
        await other.shutdown()
      }
    } finally {
      await sdk.shutdown()
    }
  })

  it('takes a deep copy of option tiers before the first registration', async () => {
    vi.stubEnv('III_FX', undefined)
    const read = ['orders']
    const unknown = ['legacy::get']
    const tier = { name: 'local', grade: 'confirmed', effects: { read }, unknown } satisfies FxTier
    const tiers = [tier]
    const sdk = makeWorker({ tiers })
    try {
      read[0] = 'replacement'
      unknown.push('legacy::write')
      tier.name = 'different'
      tiers.length = 0
      sockets[0].simulateOpen()
      expect(sockets[0].registerData().fx).toEqual({
        tiers: [{ name: 'local', grade: 'confirmed', effects: { read: ['orders'] }, unknown: ['legacy::get'] }],
      })
    } finally {
      await sdk.shutdown()
    }
  })

  it.each([
    '{"ceiling":"confirmed","tiers":{}}',
    JSON.stringify({ tiers: [{ ...optionTier, effects: { read: ['orders:\uD800'] } }] }),
  ])('rejects malformed env before dialing, even with valid option tiers: %s', (env) => {
    vi.stubEnv('III_FX', env)
    expect(() => makeWorker({ tiers: [optionTier] })).toThrow('III_FX "tiers"')
    expect(sockets).toHaveLength(0)
  })

  it.each([
    { label: 'null options', fx: null },
    { label: 'a ceiling from options', fx: { ceiling: 'confirmed', tiers: [optionTier] } },
    { label: 'missing tiers', fx: {} },
    { label: 'sparse tiers', fx: { tiers: Array(1) } },
    { label: 'null effects', fx: { tiers: [{ ...optionTier, effects: null }] } },
    { label: 'null grant', fx: { tiers: [{ ...optionTier, effects: { write: null } }] } },
    { label: 'null unknown', fx: { tiers: [{ ...optionTier, unknown: null }] } },
    { label: 'multi-colon selector', fx: { tiers: [{ ...optionTier, effects: { delete: ['a:b:c'] } }] } },
    { label: 'lone surrogate selector', fx: { tiers: [{ ...optionTier, effects: { write: ['\uDC00:Events'] } }] } },
    { label: 'wrong connection worker', fx: { tiers: [{ ...optionTier, effects: { connects: ['UPPER:DB'] } }] } },
    { label: 'wrong connection key', fx: { tiers: [{ ...optionTier, effects: { connects: ['a:b:c'] } }] } },
    { label: 'empty function segment', fx: { tiers: [{ ...optionTier, unknown: ['a::::b'] }] } },
    { label: 'duplicate function grant', fx: { tiers: [{ ...optionTier, unknown: ['a::b', 'a::b'] }] } },
  ])('rejects $label before dialing even when env tiers win', ({ fx }) => {
    vi.stubEnv('III_FX', JSON.stringify({ tiers: [envTier] }))
    expect(() => makeWorker(fx as FxOptions)).toThrow('options.fx')
    expect(sockets).toHaveLength(0)
  })
})
