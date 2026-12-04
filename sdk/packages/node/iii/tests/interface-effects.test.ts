import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { IIIClient } from '../src/types'

/**
 * The SDK reads the `interface.json` of the worker, and sends what the file
 * says about a function with the registration of that function.
 */
vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { registerWorker } = await import('../src/index')
const { forgetInterface, INTERFACE_ENV, readInterface } = await import('../src/interface')

const options = { otel: { enabled: false }, enableMetricsReporting: false }
const made: IIIClient[] = []
let folder: string

const INTERFACE = {
  worker: 'notes',
  functions: [
    {
      id: 'notes::delete',
      grade: 'confirmed',
      laws: [],
      effects: [
        { kind: 'delete', name: 'notes:Notes', place: { memory: 'notes' }, grade: 'ran' },
        { kind: 'call', function: 'audit::record', grade: 'seen' },
        { kind: 'write', name: 'audit:AuditLog', by: 'audit::record' },
      ],
    },
    { id: 'notes::save', grade: 'confirmed', laws: ['idempotent'], effects: [] },
    { id: 'state::get', grade: 'unknown', laws: null, effects: null },
  ],
}

/** The `effects` field of the registration of each function that a worker sent. */
function registered(ids: string[]): Record<string, unknown> {
  const client = registerWorker('ws://interface.test', options)
  made.push(client)
  const socket = fake.lastSocket()
  for (const id of ids) {
    client.registerFunction(id, async () => null)
  }
  socket.open()
  return Object.fromEntries(socket.framesOf('registerfunction').map((frame) => [frame.id, frame.effects]))
}

beforeEach(() => {
  folder = mkdtempSync(join(tmpdir(), 'iii-interface-'))
  forgetInterface()
})

afterEach(async () => {
  await Promise.all(made.splice(0).map((client) => client.shutdown()))
  rmSync(folder, { recursive: true, force: true })
  delete process.env[INTERFACE_ENV]
})

describe('the interface.json of the worker', () => {
  it('gives each function its own effects, its grade and its laws', () => {
    const functions = readInterface(JSON.stringify(INTERFACE))
    expect(functions.get('notes::delete')).toEqual({
      // The copy of what `audit::record` does stays out.
      list: [
        { kind: 'delete', name: 'notes:Notes', place: { memory: 'notes' }, grade: 'ran' },
        { kind: 'call', function: 'audit::record', grade: 'seen' },
      ],
      grade: 'confirmed',
      laws: [],
    })
    expect(functions.get('notes::save')).toEqual({ list: [], grade: 'confirmed', laws: ['idempotent'] })
    // A function with no effects in the file is not known.
    expect(functions.has('state::get')).toBe(false)
  })

  it('goes with the registration of each function that the file knows', () => {
    process.env[INTERFACE_ENV] = join(folder, 'interface.json')
    writeFileSync(process.env[INTERFACE_ENV], JSON.stringify(INTERFACE))
    const sent = registered(['notes::save', 'notes::other'])
    expect(sent['notes::save']).toEqual({ list: [], grade: 'confirmed', laws: ['idempotent'] })
    expect(sent['notes::other']).toBeUndefined()
  })

  it('changes nothing for a worker with no file', () => {
    process.env[INTERFACE_ENV] = join(folder, 'missing.json')
    expect(registered(['notes::save'])).toEqual({ 'notes::save': undefined })
  })

  it('gives no list when the file is not valid', () => {
    process.env[INTERFACE_ENV] = join(folder, 'interface.json')
    writeFileSync(process.env[INTERFACE_ENV], '{"worker": "notes"}')
    expect(registered(['notes::save'])).toEqual({ 'notes::save': undefined })
  })
})
