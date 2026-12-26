import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { Interface, locate } from '../src/interface'

/** The cases that every SDK runs (`sdk/fixtures/fx/interface-cases.json`). */
const CASES = resolve(__dirname, '../../../../fixtures/fx/interface-cases.json')

type Case = {
  name: string
  files: Record<string, unknown>
  program: string
  env?: string
  after_start?: Record<string, unknown>
  register: string[]
  expect: { start_warning: boolean; reason?: string; effects: Record<string, unknown>; warned: string[] }
}

const { cases } = JSON.parse(readFileSync(CASES, 'utf8')) as { cases: Case[] }

describe('interface.json (shared cases)', () => {
  it('has the cases', () => {
    expect(cases.length).toBeGreaterThanOrEqual(8)
  })

  it.each(cases.map((c) => [c.name, c] as const))('%s', (_name, c) => {
    const root = realpathSync(mkdtempSync(join(tmpdir(), 'iii-fx-')))
    try {
      const write = (files: Record<string, unknown>) => {
        for (const [path, content] of Object.entries(files)) {
          const file = join(root, path)
          if (content === null) {
            rmSync(file)
            continue
          }
          mkdirSync(dirname(file), { recursive: true })
          writeFileSync(file, typeof content === 'string' ? content : JSON.stringify(content))
        }
      }
      write(c.files)
      const program = join(root, c.program)
      mkdirSync(program, { recursive: true })
      const env = c.env === undefined ? undefined : c.env === '' ? '' : join(root, c.env)

      const { iface, warning } = Interface.load(locate(env, program))
      expect(warning !== undefined).toBe(c.expect.start_warning)
      if (c.expect.reason) expect(warning).toContain(c.expect.reason)
      if (c.after_start) write(c.after_start)

      const effects: Record<string, unknown> = {}
      const warned: string[] = []
      for (const id of c.register) {
        const sent = iface.effects(id)
        if (warning) expect(iface.schemas(id)).toEqual({})
        effects[id] = sent.effects ?? null
        if (sent.warning) warned.push(id)
      }
      expect(effects).toEqual(c.expect.effects)
      expect(warned).toEqual(c.expect.warned)
    } finally {
      rmSync(root, { recursive: true, force: true })
    }
  })
})
