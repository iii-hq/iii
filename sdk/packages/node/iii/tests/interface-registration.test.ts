import { EventEmitter } from 'node:events'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, describe, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'

class MockWebSocket extends EventEmitter {
  static readonly OPEN = 1
  readyState = 0
  send(_data: string, callback?: (error?: Error) => void): void {
    callback?.()
  }
  ping(): void {
    return
  }
  close(): void {
    this.readyState = 3
  }
  terminate(): void {
    this.readyState = 3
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

type Internal = IIIClient & { functions: Map<string, { message: Record<string, unknown> }> }

describe('a registration takes its entry of interface.json', () => {
  it('sends the entry, and keeps it in the message that a reconnect sends', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const sdk = registerWorker('ws://fx.test', {
      otel: { enabled: false },
      enableMetricsReporting: false,
      reconnectionConfig: { maxRetries: 0 },
    }) as Internal
    try {
      sdk.registerFunction('notes::save', async () => ({}))
      sdk.registerFunction('notes::other', async () => ({}))

      expect(sdk.functions.get('notes::save')?.message.effects).toEqual({
        list: [{ kind: 'write', name: 'notes:Notes' }],
        grade: 'confirmed',
        laws: ['idempotent'],
      })
      expect(sdk.functions.get('notes::other')?.message).not.toHaveProperty('effects')
      expect(warn.mock.calls.filter(([text]) => String(text).includes('notes::other'))).toHaveLength(1)
    } finally {
      warn.mockRestore()
      await sdk.shutdown()
    }
  })
})
