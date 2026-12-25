// teller: it calls another worker in a loop, from its start on, and in a function. Two functions
// need one key, and the second one waits for the end of the first one.
import { appendFile } from 'node:fs/promises'
import { registerWorker } from 'iii-sdk'
import type { Call, File, Fn, Fx, Write } from 'iii-sdk/fx'

type Key = Fn<'vault::key'>

const iii = registerWorker(process.env.III_URL!)

const watch = (): Promise<any> =>
  iii.call({ function_id: 'vault::watch', payload: {}, timeoutMs: 3000 })

const look = () => void watch().catch(() => {})
look()
setInterval(look, 300)

iii.registerFunction('teller::name', async () => ({ name: 'teller' }))

iii.registerFunction('teller::peek', async () => {
  const { changed } = await watch()
  if (changed) {
    return { again: true }
  }
  return {}
})

const key = (): Promise<any> =>
  iii.call({ function_id: 'vault::key', payload: {}, timeoutMs: 3000 })

let opens: Promise<boolean> | undefined

iii.registerFunction('teller::open', async () => {
  opens = key().then(
    () => true,
    () => false,
  )
  return { open: await opens }
})

iii.registerFunction('teller::reset', async () => {
  const before = opens
  await key() satisfies Fx<Call<Key>>
  if ((await before) === false) {
    return { opened: 'by reset' }
  }
  return {}
})

type Log = File<'/work/teller.log'>
let version = 0

iii.registerFunction('teller::read', async () => {
  const before = version
  await key()
  if (version !== before) {
    return { changed: true }
  }
  return {}
})

iii.registerFunction('teller::write', async () => {
  version += 1
  await appendFile('/work/teller.log', 'a line') satisfies Fx<Write<Log>>
  return {}
})

iii.registerFunction('teller::stay', async ({ ms }: { ms: number }) => {
  await new Promise((done) => setTimeout(done, ms))
  return {}
})
