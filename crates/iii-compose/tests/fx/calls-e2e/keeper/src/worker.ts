// keeper: what it does when its engine starts again or gives an error, when an observer calls it,
// and when the engine names no worker.
import { setTimeout as sleep } from 'node:timers/promises'
import { registerWorker } from 'iii-sdk'
import type { Call, Fn, Fx } from 'iii-sdk/fx'

type Take = Fn<'stock::take'>
type Count = Fn<'stock::count'>

const iii = registerWorker(process.env.III_URL!)

/** The scan does not know the id. */
const call = (parts: string[], payload: object = {}): Promise<any> =>
  iii.call({ function_id: parts.join('::'), payload, timeoutMs: 3000 })

const list = () => call(['engine', 'workers', 'list'])

async function engineStart(): Promise<number | undefined> {
  const { workers } = await list().catch(() => ({ workers: [] }))
  return workers.find((worker: any) => worker.runtime === 'engine')?.connected_at_ms
}

/** The job runs after the answer. It starts again only when the engine started again. */
iii.registerFunction('keeper::job', async () => {
  const before = await engineStart()
  const job = async () => {
    const step = () => call(['engine', 'workers', 'info'], { name: 'keeper' })
    const done = await step().catch(() => undefined)
    if (done) return
    for (let now = before; !now || now === before; now = await engineStart()) {
      await sleep(100)
    }
    await step()
  }
  void job()
  return { ok: true }
})

iii.registerFunction('keeper::take', async () => {
  try {
    return await call(['stock', 'take']) satisfies Fx<Call<Take>>
  } catch (error: any) {
    if (error.code !== 'TIMEOUT') throw error
    return { later: true }
  }
})

/** The call never goes well in a case. */
iii.registerFunction('keeper::lost', async ({ skip }: { skip?: boolean } = {}) => {
  if (skip) return {}
  return call(['stock', 'count']).catch(() => ({})) satisfies Fx<Call<Count>>
})

/** No type says what it calls. */
iii.registerFunction('keeper::silent', async ({ pay }: { pay?: boolean } = {}) => {
  if (pay) await call(['bank', 'pay']).catch(() => {})
  return {}
})

iii.registerFunction('keeper::who', async () => {
  const now = iii.currentInvocation()
  if (now?.activation) {
    return { observer: true }
  }
  return { caller: now?.caller?.worker_id }
})

iii.registerFunction('keeper::names', async () => {
  const { workers } = await list()
  if (!workers.length) {
    return { alone: true }
  }
  return { names: workers.length }
})
