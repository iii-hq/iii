import { EventEmitter } from 'node:events'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, describe, expect, it, vi } from 'vitest'

// Records the frames sent, and turns terminate() into 'close' so a reconnect can run.
const sockets: MockWebSocket[] = []

class MockWebSocket extends EventEmitter {
  static readonly OPEN = 1
  readyState = 0
  readonly sent: string[] = []
  constructor() {
    super()
    sockets.push(this)
  }
  send(data: string, callback?: (error?: Error) => void): void {
    this.sent.push(data)
    callback?.()
  }
  ping(): void {
    return
  }
  close(): void {
    this.readyState = 3
  }
  terminate(): void {
    if (this.readyState === 3) return
    this.readyState = 3
    this.emit('close')
  }
  simulateOpen(): void {
    this.readyState = MockWebSocket.OPEN
    this.emit('open')
    this.emit('message', JSON.stringify({ type: 'workerregistered', worker_id: 'w-1' }))
  }
  registration(id: string): Record<string, unknown> | undefined {
    return this.sent
      .map((frame) => JSON.parse(frame) as Record<string, unknown>)
      .find((frame) => frame.type === 'registerfunction' && frame.id === id)
  }
}

vi.mock('ws', () => ({ WebSocket: MockWebSocket, default: { WebSocket: MockWebSocket } }))

const dir = mkdtempSync(join(tmpdir(), 'iii-fx-client-'))
const file = join(dir, 'interface.json')
writeFileSync(
  file,
  JSON.stringify({
    functions: [
      {
        id: 'notes::save',
        grade: 'confirmed',
        laws: ['idempotent'],
        effects: [{ kind: 'write', name: 'notes:Notes' }],
      },
    ],
  }),
)
const previous = process.env.III_INTERFACE
process.env.III_INTERFACE = file
vi.resetModules()
const { registerWorker } = await import('../src/iii')

afterAll(() => {
  if (previous === undefined) delete process.env.III_INTERFACE
  else process.env.III_INTERFACE = previous
  rmSync(dir, { recursive: true, force: true })
})

describe('a registration takes its entry of interface.json', () => {
  it('sends the entry, and sends it again on a reconnect', async () => {
    vi.useFakeTimers()
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const sdk = registerWorker('ws://fx.test', {
      otel: { enabled: false },
      enableMetricsReporting: false,
      reconnectionConfig: { initialDelayMs: 10, jitterFactor: 0 },
    })
    const entry = {
      list: [{ kind: 'write', name: 'notes:Notes' }],
      grade: 'confirmed',
      laws: ['idempotent'],
    }
    try {
      sdk.registerFunction('notes::save', async () => ({}))
      sdk.registerFunction('notes::other', async () => ({}))

      const first = sockets[0]
      first.simulateOpen()
      expect(first.registration('notes::save')?.effects).toEqual(entry)
      expect(first.registration('notes::other')).toBeDefined()
      expect(first.registration('notes::other')).not.toHaveProperty('effects')

      first.terminate()
      await vi.advanceTimersByTimeAsync(50)
      const second = sockets[1]
      expect(second).toBeDefined()
      second.simulateOpen()
      expect(second.registration('notes::save')?.effects).toEqual(entry)
      expect(second.registration('notes::other')).not.toHaveProperty('effects')

      expect(warn.mock.calls.filter(([text]) => String(text).includes('notes::other'))).toHaveLength(1)
    } finally {
      warn.mockRestore()
      vi.useRealTimers()
      await sdk.shutdown()
    }
  })
})
