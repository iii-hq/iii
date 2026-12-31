import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, describe, expect, it } from 'vitest'
import { fn, registerWorker } from '../src/index'
import type { FunctionRef } from '../src/types'
import { bridgeIII } from './bridge-utils'
import { engineWsUrl, execute, iii as setupWorker, uniqueWorkerName } from './utils'

/** `fn` against the engine: the worker's manifest and interface.json, as a started worker reads them. */

// The setup's clients would register the definitions too.
await setupWorker.shutdown()
await bridgeIII.shutdown()

// A worker folder: its manifest names the worker, its interface.json gives a schema.
const name = `fn-e2e-${crypto.randomUUID().slice(0, 8)}`
const root = realpathSync(mkdtempSync(join(tmpdir(), 'iii-fn-e2e-')))
mkdirSync(join(root, 'src'))
writeFileSync(join(root, 'iii.worker.yaml'), `iii: v1\nname: ${name} # the worker\n`)
const request = { type: 'number' }
writeFileSync(
  join(root, 'interface.json'),
  JSON.stringify({
    worker: name,
    functions: [{ id: `${name}::double`, request, response: null, grade: 'declared', laws: [], effects: [] }],
  }),
)
const argv1 = process.argv[1]
const interfaceEnv = process.env.III_INTERFACE
process.argv[1] = join(root, 'src', 'main.js')
delete process.env.III_INTERFACE

afterAll(() => {
  process.argv[1] = argv1
  if (interfaceEnv !== undefined) process.env.III_INTERFACE = interfaceEnv
  rmSync(root, { recursive: true, force: true })
})

describe('fn against the engine', () => {
  it('registers a definition made before the client and one made after, and the engine routes their calls', async () => {
    const refs: FunctionRef[] = []
    // Calls go through the engine: no local dispatch.
    refs.push(
      fn(
        async function double(n: number) {
          return n * 2
        },
        { localDispatch: false },
      ),
    )
    const worker = registerWorker(engineWsUrl, { workerName: uniqueWorkerName('fn') })
    try {
      refs.push(
        fn(
          async function triple(n: number) {
            return n * 3
          },
          { localDispatch: false },
        ),
      )
      // Not named `double` and `triple`: esbuild renames a function beside a binding of its name.
      const [before, after] = refs
      expect([before.id, after.id]).toEqual([`${name}::double`, `${name}::triple`])

      const info = await execute(() =>
        worker.call<{ function_id: string }, Record<string, unknown>>({
          function_id: 'engine::functions::info',
          payload: { function_id: before.id },
        }),
      )
      expect(info).toMatchObject({ function_id: before.id, request_schema: request })
      expect(info).not.toHaveProperty('response_schema')

      expect(await execute(() => worker.call({ function_id: before.id, payload: 21 }))).toBe(42)
      expect(await execute(() => worker.call({ function_id: after.id, payload: 7 }))).toBe(21)
    } finally {
      for (const ref of refs) ref.unregister()
      await worker.shutdown()
    }
  })
})
